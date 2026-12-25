//! What a request wants to be taken from documents before it is run: the
//! values of its `terms` clauses. Vectors are taken care of in
//! [`nearest`](super::nearest), within the same limits.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use ruskdb_common::{Error, Result};
use ruskdb_metastore::Expand;
use serde_json::Value;

use super::{Scope, SearchService};
use crate::fetch::values_at;
use crate::knn;
use crate::query::lookups::{TermsLookup, asks_terms, terms_lookups};
use crate::query::wrapper::has_wrapped;
use crate::request::SourceFilter;
use crate::response::Hit;

/// Documents one request may take something from.
const MAX_LOOKUPS: usize = 100;
/// Bytes of values put into one request. Many clauses may want the same.
const MAX_BYTES: usize = 64 << 20;

/// What a request has taken from documents so far.
pub(super) struct Taken {
    lookups: usize,
    bytes: usize,
    terms: HashMap<TermsLookup, Arc<Vec<Value>>>,
    /// The indexes whose latest state has been asked for.
    pub up_to_date: HashSet<String>,
}

impl Taken {
    pub fn nothing() -> Self {
        Self { lookups: 0, bytes: 0, terms: HashMap::new(), up_to_date: HashSet::new() }
    }

    /// Accounts for one more document.
    pub fn one_more(&mut self) -> Result<()> {
        self.lookups += 1;
        if self.lookups > MAX_LOOKUPS {
            return Err(Error::invalid(format!("more than {MAX_LOOKUPS} documents are to be looked up")));
        }
        Ok(())
    }

    fn put(&mut self, values: &[Value]) -> Result<Value> {
        let bytes = |value: &Value| size_of::<Value>() + value.as_str().map_or(0, str::len);
        self.bytes += values.iter().map(bytes).sum::<usize>();
        if self.bytes > MAX_BYTES {
            return Err(Error::invalid(format!(
                "the values that [terms] clauses look up take more than {MAX_BYTES} bytes"
            )));
        }
        Ok(Value::Array(values.to_vec()))
    }
}

/// Whether there is anything to look up, or a query that has to be taken out
/// of its wrapper to know.
pub(super) fn asks(dsl: &Value) -> bool {
    has_wrapped(dsl) || knn::asks_lookup(dsl) || asks_terms(dsl)
}

impl SearchService {
    /// Puts the values into all `terms` clauses that say where they are.
    pub(super) async fn fill_terms(&self, dsl: &mut Value, expand: Expand, taken: &mut Taken) -> Result<()> {
        for (place, lookup) in terms_lookups(dsl) {
            let values = match taken.terms.get(&lookup) {
                Some(known) => known.clone(),
                None => {
                    taken.one_more()?;
                    let values = Arc::new(self.terms_at(&lookup, expand).await?);
                    taken.terms.insert(lookup, values.clone());
                    values
                }
            };
            *place = taken.put(&values)?;
        }
        Ok(())
    }

    /// None if there is no such document, or if its source is not kept.
    async fn terms_at(&self, lookup: &TermsLookup, expand: Expand) -> Result<Vec<Value>> {
        let TermsLookup { index, id, path } = lookup;
        let index = self.only_index(index, expand).await?;
        let hit = self.document(index, id.clone(), path.clone()).await?;
        let Some(source) = hit.and_then(|hit| hit.source) else { return Ok(Vec::new()) };
        let source: Value = serde_json::from_str(source.get()).map_err(Error::internal)?;
        let values = values_at(&source, path).into_iter();
        Ok(values.filter(|value| !value.is_null() && !value.is_object()).cloned().collect())
    }

    /// The index that a name stands for, or the name.
    pub(super) async fn only_index(&self, name: &str, expand: Expand) -> Result<String> {
        Ok(match &self.resolve(Scope { expression: name, expand }).await?[..] {
            [only] => only.index.clone(),
            _ => name.to_string(),
        })
    }

    /// One field of a document. Boxed, as this is a search within a search.
    pub(super) fn document(
        &self,
        index: String,
        id: String,
        field: String,
    ) -> BoxFuture<'static, Result<Option<Hit>>> {
        let service = self.clone();
        let filter = SourceFilter { includes: vec![field], ..SourceFilter::default() };
        async move {
            let ids = vec![id.clone()];
            let mut found = service.documents(&index, ids, Some(Some(filter)), Duration::ZERO).await?;
            Ok(found.remove(&id))
        }
        .boxed()
    }
}
