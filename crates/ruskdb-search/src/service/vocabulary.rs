//! The terms of a field as a whole: completions, corrections and counts per
//! term.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use futures::{StreamExt, TryStreamExt};
use ruskdb_common::{Error, FieldType, Result};
use ruskdb_metastore::{Access, Expand, Manifest};
use ruskdb_split::DocMapper;
use serde_json::{Value, json};

use super::{SearchService, join_err, state_of};
use crate::aggs;
use crate::leaf;
use crate::response::{SearchResponse, SearchStats};
use crate::suggest::{self, Completion, Correction, Vocabulary};

/// Terms read per field for a vocabulary. Beyond this, completions and
/// corrections see only part of the field's terms.
const MAX_VOCABULARY_TERMS: usize = 2_000_000;

#[derive(Debug, serde::Serialize)]
pub struct SuggestResponse {
    pub took_ms: f64,
    pub completions: Vec<Completion>,
    pub correction: Option<Correction>,
}

impl SearchService {
    /// Every term of `field` with its document count, sorted by term.
    pub(super) async fn vocabulary(
        &self,
        index: &str,
        manifest: &Arc<Manifest>,
        field: &str,
    ) -> Result<Arc<Vocabulary>> {
        let ctx = self.context(manifest).await?;
        let (tantivy_field, field_type) = ctx
            .builder
            .mapper()
            .field(field)
            .ok_or_else(|| Error::InvalidRequest(format!("no mapping found for field [{field}]")))?;
        if !matches!(field_type, FieldType::Text | FieldType::Keyword) {
            return Err(Error::InvalidRequest(format!("field [{field}] is not a text or keyword field")));
        }
        let key = (index.to_string(), field.to_string(), state_of(manifest));
        let build = async {
            let opened = AtomicUsize::new(0);
            let mut counts: HashMap<String, u64> = HashMap::new();
            for split in &manifest.splits {
                let schema = ctx.builder.mapper().schema();
                let searcher = self.reader(index, split, schema, &opened).await?.searcher;
                let pool = self.inner.io_pool.clone();
                let terms =
                    tokio::task::spawn_blocking(move || leaf::term_counts(&searcher, tantivy_field, &pool))
                        .await
                        .map_err(join_err)??;
                for (term, count) in terms {
                    if counts.len() >= MAX_VOCABULARY_TERMS && !counts.contains_key(&term) {
                        continue;
                    }
                    *counts.entry(term).or_default() += count;
                }
            }
            let mut vocabulary: Vocabulary = counts.into_iter().collect();
            vocabulary.sort_unstable();
            Ok::<_, Error>(Arc::new(vocabulary))
        };
        self.inner.vocabularies.try_get_with(key, build).await.map_err(|e: Arc<Error>| (*e).clone())
    }

    /// Completions for the last word of `text` and a spelling correction for
    /// the words before it (and for the last word if nothing completes it).
    pub async fn suggest(
        &self,
        index: &str,
        field: &str,
        text: &str,
        size: usize,
    ) -> Result<SuggestResponse> {
        self.settled(index.into(), || self.suggest_once(index, field, text, size)).await
    }

    async fn suggest_once(
        &self,
        index: &str,
        field: &str,
        text: &str,
        size: usize,
    ) -> Result<SuggestResponse> {
        let started = Instant::now();
        let targets = self.resolve(index).await?;
        let [target] = targets.as_slice() else {
            return Err(Error::invalid(format!("suggestions come from one index, and [{index}] is several")));
        };
        if target.filter.is_some() {
            // They come from all documents, also those it hides.
            return Err(Error::invalid(format!("[{index}] has a filter, which suggestions cannot respect")));
        }
        let (metastore, staleness) = (&self.inner.metastore, self.inner.config.manifest_staleness);
        let manifest = metastore.manifest_of(target, &Expand::DOCUMENTS, staleness).await?;
        let manifest = manifest.ok_or_else(|| Error::NotFound(format!("index [{index}]")))?;
        manifest.check(Access::Read)?;
        let index = target.index.as_str();
        let vocabulary = self.vocabulary(index, &manifest, field).await?;
        let ctx = self.context(&manifest).await?;
        let is_text = matches!(ctx.builder.mapper().field(field), Some((_, FieldType::Text)));
        let size = size.clamp(1, 100);

        let (completions, correction) = if !is_text {
            // Keyword values are whole strings: complete the input as typed.
            (suggest::complete(&vocabulary, text, size), None)
        } else {
            // Analyze as the field does, so input matches indexed terms.
            let words: Vec<String> =
                ctx.builder.tokens(field, text).into_iter().map(|(_, word)| word).collect();
            let typing_last = !text.ends_with(char::is_whitespace);
            let (head, last) = match (words.split_last(), typing_last) {
                (Some((last, head)), true) => (head, Some(last)),
                _ => (&words[..], None),
            };
            let fixed_head = suggest::correct(&vocabulary, head);
            let head_text = match &fixed_head {
                Some(fixed) => fixed.text.clone(),
                None => head.join(" "),
            };
            let completions: Vec<Completion> = match last {
                Some(last) => suggest::complete(&vocabulary, last, size)
                    .into_iter()
                    .map(|c| Completion {
                        text: if head_text.is_empty() { c.text } else { format!("{head_text} {}", c.text) },
                        doc_count: c.doc_count,
                    })
                    .collect(),
                None => Vec::new(),
            };
            // A last word nothing completes is probably misspelt, not unfinished.
            let correction = match (last, completions.is_empty()) {
                (Some(_), true) => suggest::correct(&vocabulary, &words),
                (Some(last), false) => fixed_head.map(|mut fixed| {
                    fixed.text = format!("{} {last}", fixed.text);
                    fixed
                }),
                (None, _) => fixed_head,
            };
            (completions, correction)
        };
        Ok(SuggestResponse { took_ms: started.elapsed().as_secs_f64() * 1000.0, completions, correction })
    }
}

/// A request that is exactly one `terms` aggregation on a keyword field,
/// over every document. Its answer is in the term dictionaries.
pub(super) struct TermsFromDictionary {
    name: String,
    field: tantivy::schema::Field,
    size: usize,
}

impl TermsFromDictionary {
    pub(super) fn detect(aggs: &Value, mapper: &DocMapper) -> Option<Self> {
        let aggs = aggs.as_object().filter(|o| o.len() == 1 && mapper.doc_count().is_none())?;
        let (name, agg) = aggs.iter().next()?;
        // No sub-aggregations and no options that change bucket selection.
        let agg = agg.as_object().filter(|o| o.len() == 1)?;
        let terms = agg.get("terms")?.as_object()?;
        if terms.keys().any(|k| k != "field" && k != "size") {
            return None;
        }
        let name_of_field = terms.get("field")?.as_str()?;
        let (field, field_type) = mapper.field(name_of_field)?;
        if field_type != FieldType::Keyword || !mapper.mapped(name_of_field)?.indexed {
            return None;
        }
        let size = match terms.get("size") {
            None => 10,
            Some(size) => size.as_u64().filter(|&n| n > 0)? as usize,
        };
        Some(Self { name: name.clone(), field, size })
    }
}

impl SearchService {
    pub(super) async fn terms_from_dictionary(
        &self,
        index: &str,
        manifest: &Arc<Manifest>,
        plan: TermsFromDictionary,
        typed_keys: bool,
        mut stats: SearchStats,
        started: Instant,
    ) -> Result<SearchResponse> {
        let opened = Arc::new(AtomicUsize::new(0));
        let ctx = self.context(manifest).await?;
        let field = plan.field;
        let per_split: Vec<Vec<(String, u64)>> = futures::stream::iter(manifest.splits.iter().cloned())
            .map(|split| {
                let service = self.clone();
                let opened = opened.clone();
                let index = index.to_string();
                let ctx = ctx.clone();
                async move {
                    let schema = ctx.builder.mapper().schema();
                    let searcher = service.reader(&index, &split, schema, &opened).await?.searcher;
                    let pool = service.inner.io_pool.clone();
                    tokio::task::spawn_blocking(move || leaf::term_counts(&searcher, field, &pool))
                        .await
                        .map_err(join_err)?
                }
            })
            .buffer_unordered(self.inner.config.split_concurrency.max(1))
            .try_collect()
            .await?;
        let mut counts: HashMap<String, u64> = HashMap::new();
        for (term, count) in per_split.into_iter().flatten() {
            *counts.entry(term).or_default() += count;
        }
        let mut buckets: Vec<(String, u64)> = counts.into_iter().collect();
        buckets.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let other: u64 = buckets.iter().skip(plan.size).map(|(_, count)| count).sum();
        let shown: Vec<Value> = buckets
            .into_iter()
            .take(plan.size)
            .map(|(key, count)| json!({ "key": key, "doc_count": count }))
            .collect();
        aggs::check_buckets(shown.len())?;
        let name = if typed_keys { format!("sterms#{}", plan.name) } else { plan.name };
        stats.splits_searched = manifest.splits.len();
        stats.splits_opened = opened.load(Relaxed);
        Ok(SearchResponse {
            took: started.elapsed(),
            total: manifest.num_docs(),
            indexes: 1,
            aggregations: Some(json!({
                name: {
                    "buckets": shown,
                    "sum_other_doc_count": other,
                    "doc_count_error_upper_bound": 0,
                }
            })),
            stats,
            ..SearchResponse::default()
        })
    }
}
