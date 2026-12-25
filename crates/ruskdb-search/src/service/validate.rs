//! Looking at a query without running it.

use ruskdb_common::{IndexConfig, Problem, Result};
use serde_json::{Value, json};

use super::failures::Stop;
use super::{Scope, SearchService, join_err};
use crate::describe::describe;
use crate::query::{Built, Occasion, calls_stored_scripts};

/// What an index makes of a query.
#[derive(Debug)]
pub struct Validated {
    pub index: String,
    pub uuid: String,
    /// The query in words, or what is wrong with it.
    pub outcome: Result<String, Problem>,
}

impl SearchService {
    /// Tells for each index whether a query could be run. It is an error if
    /// it could not be run in any.
    pub async fn validate(
        &self,
        scope: impl Into<Scope<'_>>,
        query: Option<&Value>,
    ) -> Result<Vec<Validated>> {
        let everything = json!({ "match_all": {} });
        let query = query.unwrap_or(&everything);
        let parts = self.parts(scope.into()).await?;
        if parts.is_empty() {
            // It has to make sense all the same.
            let index = IndexConfig { name: "none".into(), ..IndexConfig::default() };
            self.check_query(&index, query)?;
        }
        let filters = parts.iter().filter_map(|part| part.filter.as_deref());
        let may_call = calls_stored_scripts(query) || filters.into_iter().any(calls_stored_scripts);
        let scripts = self.scripts_if(may_call).await?;
        let mut validated = Vec::with_capacity(parts.len());
        for part in parts {
            let ctx = self.context(&part.manifest)?;
            let whole = part
                .filter
                .as_ref()
                .map(|filter| json!({ "bool": { "must": [query], "filter": [**filter] } }));
            let (whole, scripts) = (whole.unwrap_or_else(|| query.clone()), scripts.clone());
            let (building, occasion) = (ctx.clone(), Occasion { scripts, ..Occasion::now() });
            let built = tokio::task::spawn_blocking(move || building.builder.build_on(&whole, &occasion));
            let outcome = match built.await.map_err(join_err)?.map_err(Stop::of_query) {
                Ok(Built { query, .. }) => Ok(describe(&*query, ctx.builder.mapper().schema()).text),
                Err(Stop::Index(problem)) => Err(problem),
                Err(Stop::Request(error)) => return Err(error),
            };
            let manifest = &part.manifest;
            validated.push(Validated {
                index: manifest.config.name.clone(),
                uuid: manifest.uuid.clone(),
                outcome,
            });
        }
        Ok(validated)
    }
}
