//! What searches need for the sets of synonyms of an index.
//!
//! The manifest of an index says which versions these are, so whatever is
//! kept for an index is right for as long as it is for the same manifest or
//! the same configuration. That needs no look at anything else.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use ruskdb_analysis::{Shelf, SynonymMap, SynonymSets};
use ruskdb_common::{Error, Result, SynonymVersion};
use ruskdb_metastore::Manifest;

use super::{KnownContext, QueryContext, SearchService, join_err};

/// Memory for analyzed rules that indexes with the same sets share, and that
/// are left over from an index as it was a moment ago.
const SHARED_BYTES: u64 = 128 << 20;

/// Memory for the analyzed rules of the indexes that are ready to be
/// searched. Those that have been ready for longest have to be made ready
/// again when there are too many.
const READY_BYTES: usize = 256 << 20;

pub(super) struct Analyzed(moka::sync::Cache<String, Arc<SynonymMap>>);

impl Default for Analyzed {
    fn default() -> Self {
        let weigh =
            |key: &String, map: &Arc<SynonymMap>| u32::try_from(key.len() + map.bytes()).unwrap_or(u32::MAX);
        Self(moka::sync::Cache::builder().max_capacity(SHARED_BYTES).weigher(weigh).build())
    }
}

impl Shelf for Analyzed {
    fn get_or_make(&self, key: String, make: &mut dyn FnMut() -> Arc<SynonymMap>) -> Arc<SynonymMap> {
        self.0.get_with(key, make)
    }
}

impl SearchService {
    /// These versions of sets of synonyms with their rules, for analyzers.
    pub async fn synonyms(&self, versions: &BTreeMap<String, SynonymVersion>) -> Result<SynonymSets> {
        let mut sets = SynonymSets::default();
        for (name, version) in versions {
            let rules = self.inner.metastore.synonym_rules(version).await?;
            sets.insert(name.clone(), version.object.clone(), rules);
        }
        sets.keep_on(self.inner.synonyms.clone());
        Ok(sets)
    }

    /// Gets an index ready that uses sets of synonyms. This is seen through if
    /// the caller goes away: the next one needs it too, and its turn lasts for
    /// as long as it takes.
    pub(super) async fn context_with_synonyms(&self, manifest: &Arc<Manifest>) -> Result<Arc<QueryContext>> {
        let (service, manifest) = (self.clone(), manifest.clone());
        let making = tokio::spawn(async move { service.make_ready(&manifest).await });
        making.await.map_err(join_err)?
    }

    async fn make_ready(&self, manifest: &Arc<Manifest>) -> Result<Arc<QueryContext>> {
        let inner = &self.inner;
        let sets = self.synonyms(&manifest.config.synonym_sets).await?;
        // Analyzing the rules of a large set takes a while.
        let _turn = inner.slow_builds.acquire().await.map_err(Error::internal)?;
        if let Some(ctx) = self.known_context(manifest) {
            return Ok(ctx);
        }
        let config = manifest.clone();
        let make = move || QueryContext::new(&config.config, Some(sets)).map(Arc::new);
        let ctx = tokio::task::spawn_blocking(make).await.map_err(join_err)??;
        let mut contexts = inner.contexts.lock();
        contexts.insert(manifest.config.name.clone(), (Arc::downgrade(manifest), ctx.clone()));
        make_room(&mut contexts, READY_BYTES);
        Ok(ctx)
    }
}

/// Forgets what has been ready for longest until the rules of the others take
/// no more than `most` bytes. What was made last stays.
fn make_room(contexts: &mut HashMap<String, KnownContext>, most: usize) {
    let with_sets = contexts.iter().filter(|(_, (_, ctx))| !ctx.config.synonym_sets.is_empty());
    let mut by_age: Vec<(Option<u64>, String)> =
        with_sets.map(|(name, (_, ctx))| (ctx.number, name.clone())).collect();
    by_age.sort_unstable_by(|a, b| b.cmp(a));
    let (mut seen, mut bytes) = (HashSet::new(), 0);
    for (n, (_, name)) in by_age.iter().enumerate() {
        let Some((_, ctx)) = contexts.get(name) else { continue };
        for map in ctx.builder.mapper().synonyms() {
            if seen.insert(Arc::as_ptr(map)) {
                bytes += map.bytes();
            }
        }
        if bytes > most && n > 0 {
            contexts.remove(name);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Weak;

    use ruskdb_common::{IndexConfig, SynonymRules};
    use serde_json::json;

    use super::*;

    /// An index that is ready, with the rules of a set analyzed.
    fn ready(shelf: &Arc<Analyzed>, tokenizer: &str) -> KnownContext {
        let config = json!({
            "name": "a",
            "analysis": {
                "filter": { "same": { "type": "synonym", "synonyms_set": "s", "updateable": true } },
                "analyzer": { "search": { "tokenizer": tokenizer, "filter": ["same"] } },
            },
            "mapping": { "fields": { "t": { "type": "text", "search_analyzer": "search" } } },
            "synonym_sets": { "s": { "version": 1, "object": "o", "rules": 100, "bytes": 1000 } },
        });
        let config: IndexConfig = serde_json::from_value(config).unwrap();
        let rules: SynonymRules =
            (0..100).map(|n| (n.to_string(), format!("word{n}, other{n}, two words {n}"))).collect();
        let mut sets = SynonymSets::default();
        sets.insert("s".into(), "o".into(), Arc::new(rules));
        sets.keep_on(shelf.clone());
        (Weak::new(), Arc::new(QueryContext::new(&config, Some(sets)).unwrap()))
    }

    #[test]
    fn rules_are_shared_and_take_only_so_much_memory() {
        let shelf = Arc::new(Analyzed::default());
        let bytes = |(_, ctx): &KnownContext| -> usize {
            ctx.builder.mapper().synonyms().map(|map| map.bytes()).sum()
        };
        let mut contexts: HashMap<String, KnownContext> = HashMap::new();
        let mut add = |name: &str, tokenizer: &str| {
            let made = ready(&shelf, tokenizer);
            let one = bytes(&made);
            contexts.insert(name.into(), made);
            // Room for two and a half.
            make_room(&mut contexts, one * 5 / 2);
            let mut names: Vec<&str> = contexts.keys().map(String::as_str).collect();
            names.sort_unstable();
            (one, names.join(" "))
        };
        let (one, _) = add("a", "standard");
        assert!(one > 100 * 30, "{one}");
        assert_eq!(add("b", "standard").1, "a b");
        assert_eq!(add("c", "standard").1, "a b c", "they are the same rules");
        assert_eq!(add("d", "whitespace").1, "a b c d");
        assert_eq!(add("e", "keyword").1, "d e", "the newest stay");
    }
}
