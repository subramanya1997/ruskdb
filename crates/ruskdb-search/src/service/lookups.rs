//! What a request wants to be taken from documents before it is run: the
//! values of its `terms` clauses, shapes, and what `more_like_this` compares
//! with. Vectors are taken care of in
//! [`nearest`](super::nearest), within the same limits.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::Expand;
use serde_json::{Map, Value};

use super::{Scope, SearchService};
use crate::fetch::values_at;
use crate::knn;
use crate::query::lookups::{
    ANY_INDEX, SOURCES, ShapeLookup, TermsLookup, asks_liked, asks_shapes, asks_terms, liked, shape_lookups,
    terms_lookups,
};
use crate::query::scalar_text;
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
    shapes: HashMap<ShapeLookup, Arc<Value>>,
}

impl Taken {
    pub fn nothing() -> Self {
        Self {
            lookups: 0,
            bytes: 0,
            terms: HashMap::new(),
            shapes: HashMap::new(),
            up_to_date: HashSet::new(),
        }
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
        self.room_for(values.iter().map(bytes).sum(), "values that [terms]")?;
        Ok(Value::Array(values.to_vec()))
    }

    fn put_shape(&mut self, shape: &Value) -> Result<Value> {
        self.room_for(bytes(shape), "shapes that")?;
        Ok(shape.clone())
    }

    fn room_for(&mut self, bytes: usize, what: &str) -> Result<()> {
        self.bytes += bytes;
        if self.bytes > MAX_BYTES {
            return Err(Error::invalid(format!(
                "the {what} clauses look up take more than {MAX_BYTES} bytes"
            )));
        }
        Ok(())
    }
}

fn bytes(value: &Value) -> usize {
    let within = match value {
        Value::String(text) => text.len(),
        Value::Array(items) => items.iter().map(bytes).sum(),
        Value::Object(object) => object.iter().map(|(key, value)| key.len() + bytes(value)).sum(),
        _ => 0,
    };
    size_of::<Value>() + within
}

/// Whether there is anything to look up, or a query that has to be taken out
/// of its wrapper to know.
pub(super) fn asks(dsl: &Value) -> bool {
    has_wrapped(dsl) || knn::asks_lookup(dsl) || asks_terms(dsl) || asks_shapes(dsl) || asks_liked(dsl)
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

    /// Puts the shapes into all clauses that say where they are.
    pub(super) async fn fill_shapes(&self, dsl: &mut Value, expand: Expand, taken: &mut Taken) -> Result<()> {
        for (asked, lookup) in shape_lookups(dsl) {
            let shape = match taken.shapes.get(&lookup) {
                Some(known) => known.clone(),
                None => {
                    taken.one_more()?;
                    let shape = Arc::new(self.shape_at(&lookup, expand).await?);
                    taken.shapes.insert(lookup, shape.clone());
                    shape
                }
            };
            asked.insert("shape".into(), taken.put_shape(&shape)?);
        }
        Ok(())
    }

    async fn shape_at(&self, lookup: &ShapeLookup, expand: Expand) -> Result<Value> {
        let ShapeLookup { index, id, path } = lookup;
        let index = self.only_index(index, expand).await?;
        let illegal = |why: String| Error::from(Problem::bad("illegal_argument_exception", why));
        let hit = self.document(index, id.clone(), Some(path.clone())).await?;
        let hit = hit.ok_or_else(|| illegal(format!("Shape with ID [{id}] not found")))?;
        let source: Value = match &hit.source {
            Some(source) => serde_json::from_str(source.get()).map_err(Error::internal)?,
            None => return Err(illegal(format!("Shape with ID [{id}] found but it has no source"))),
        };
        let mut found = Some(&source);
        for name in path.split('.') {
            found = found.and_then(|object| object.get(name));
        }
        let shape = found.or_else(|| source.get(path)).filter(|shape| !shape.is_null());
        shape
            .cloned()
            .ok_or_else(|| illegal(format!("Shape with name [{id}] found but missing {path} field")))
    }

    /// None if there is no such document, or if its source is not kept.
    async fn terms_at(&self, lookup: &TermsLookup, expand: Expand) -> Result<Vec<Value>> {
        let TermsLookup { index, id, path } = lookup;
        let index = self.only_index(index, expand).await?;
        let hit = self.document(index, id.clone(), Some(path.clone())).await?;
        let Some(source) = hit.and_then(|hit| hit.source) else { return Ok(Vec::new()) };
        let source: Value = serde_json::from_str(source.get()).map_err(Error::internal)?;
        let values = values_at(&source, path).into_iter();
        Ok(values.filter(|value| !value.is_null() && !value.is_object()).cloned().collect())
    }

    /// Puts their sources beside the documents that `more_like_this` clauses
    /// name. Without the name of an index, each that is searched is about the
    /// document of its own.
    pub(super) async fn fill_liked(
        &self,
        dsl: &mut Value,
        scope: Scope<'_>,
        taken: &mut Taken,
    ) -> Result<()> {
        for item in liked(dsl) {
            let id = scalar_text(&item["_id"])?;
            let named = item.get("_index").filter(|name| !name.is_null()).map(scalar_text).transpose()?;
            let indexes = match named {
                Some(name) => vec![(ANY_INDEX.to_string(), self.only_index(&name, scope.expand).await)],
                None => {
                    let all = self.resolve(scope).await?.into_iter().map(|target| target.index.to_string());
                    let all: BTreeSet<String> = all.collect();
                    all.into_iter().map(|index| (index.clone(), Ok(index))).collect()
                }
            };
            let mut sources = Map::new();
            for (key, index) in indexes {
                taken.one_more()?;
                let found = match index {
                    Ok(index) => self.document(index, id.clone(), None).await,
                    Err(why) => Err(why),
                };
                let source = match found {
                    Err(Error::NotFound(_)) => None,
                    Err(Error::Problem(why)) if why.kind == "index_not_found_exception" => None,
                    found => found?.and_then(|hit| hit.source),
                };
                if let Some(source) = source {
                    taken.room_for(source.get().len(), "documents that [more_like_this]")?;
                    sources.insert(key, serde_json::from_str(source.get()).map_err(Error::internal)?);
                }
            }
            item.insert(SOURCES.into(), Value::Object(sources));
        }
        Ok(())
    }

    /// The index that a name stands for, or the name.
    pub(super) async fn only_index(&self, name: &str, expand: Expand) -> Result<String> {
        Ok(match &self.resolve(Scope { expression: name, expand }).await?[..] {
            [only] => only.index.clone(),
            _ => name.to_string(),
        })
    }

    /// One field of a document, or all. Boxed, as this is a search within a
    /// search.
    pub(super) fn document(
        &self,
        index: String,
        id: String,
        field: Option<String>,
    ) -> BoxFuture<'static, Result<Option<Hit>>> {
        let service = self.clone();
        let filter = field.map(|field| SourceFilter { includes: vec![field], ..SourceFilter::default() });
        async move {
            let ids = vec![id.clone()];
            let mut found = service.documents(&index, ids, Some(filter), Duration::ZERO).await?;
            Ok(found.remove(&id))
        }
        .boxed()
    }
}
