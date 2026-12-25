//! Looking at a query without running it.

use ruskdb_common::{IndexConfig, Problem, Result};
use serde_json::{Value, json};

use super::failures::Stop;
use super::{Scope, SearchService};
use crate::describe::describe;
use crate::query::Built;

/// What an index makes of a query.
#[derive(Debug)]
pub struct Validated {
    pub index: String,
    pub uuid: String,
    /// The query in words, or what is wrong with it.
    pub outcome: Result<String, Problem>,
}

impl SearchService {
    /// Refuses a query that is wrong whatever the index. Says nothing if
    /// there is no index to try it on.
    pub async fn check_form(&self, scope: impl Into<Scope<'_>>, query: &Value) -> Result<()> {
        let parts = self.parts(scope.into()).await.unwrap_or_default();
        let Some(part) = parts.first() else { return Ok(()) };
        let ctx = self.context(&part.manifest)?;
        match ctx.builder.build_at(query, crate::query::now()).map_err(Stop::of_query) {
            Err(Stop::Request(error)) => Err(error),
            Err(Stop::Index(_)) | Ok(_) => Ok(()),
        }
    }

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
        let mut validated = Vec::with_capacity(parts.len());
        for part in parts {
            let ctx = self.context(&part.manifest)?;
            let whole = part
                .filter
                .as_ref()
                .map(|filter| json!({ "bool": { "must": [query], "filter": [**filter] } }));
            let built = ctx.builder.build_at(whole.as_ref().unwrap_or(query), crate::query::now());
            let outcome = match built.map_err(Stop::of_query) {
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
