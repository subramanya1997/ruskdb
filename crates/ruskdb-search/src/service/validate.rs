//! Looking at a query without running it.

use ruskdb_common::{Error, IndexConfig, Problem, Result};
use serde_json::{Value, json};

use super::failures::Stop;
use super::nearest::LOOKUP_FAILED;
use super::{Scope, SearchService, join_err};
use crate::describe::describe;
use crate::query::{Built, Clauses, Occasion, calls_stored_scripts};

/// What comes of looking at a query.
#[derive(Debug)]
pub enum Validation {
    /// Each index has its own answer.
    By(Vec<Validated>),
    /// No index was asked, as the query is about a vector that is not there.
    Missing(Problem),
}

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
        let scope = scope.into();
        let parts = self.parts(scope).await.unwrap_or_default();
        let Some(part) = parts.first() else { return Ok(()) };
        let looked_up = self.body_looked_up(query, scope.expand).await?;
        let query = looked_up.as_ref().unwrap_or(query);
        let ctx = self.context(&part.manifest).await?;
        let scripts = self.scripts_if(calls_stored_scripts(query)).await?;
        let occasion = Occasion { scripts, nearest: Clauses::Unasked, ..Occasion::now() };
        match ctx.builder.build_on(query, &occasion).map_err(Stop::of_query) {
            Err(Stop::Request(error)) => Err(error),
            Err(Stop::Index(_)) | Ok(_) => Ok(()),
        }
    }

    /// Tells for each index whether a query could be run. It is an error if
    /// it could not be run in any.
    pub async fn validate(&self, scope: impl Into<Scope<'_>>, query: Option<&Value>) -> Result<Validation> {
        let everything = json!({ "match_all": {} });
        let query = query.unwrap_or(&everything);
        let scope = scope.into();
        let parts = self.parts(scope).await?;
        let looked_up = match self.body_looked_up(query, scope.expand).await {
            Err(Error::Problem(problem)) if problem.kind == LOOKUP_FAILED => {
                return Ok(Validation::Missing(*problem));
            }
            looked_up => looked_up?,
        };
        let query = looked_up.as_ref().unwrap_or(query);
        let filters = parts.iter().filter_map(|part| part.filter.as_deref());
        let may_call = calls_stored_scripts(query) || filters.into_iter().any(calls_stored_scripts);
        let scripts = self.scripts_if(may_call).await?;
        if parts.is_empty() {
            // It has to make sense all the same.
            let index = IndexConfig { name: "none".into(), ..IndexConfig::default() };
            self.check_query(&index, query, &scripts)?;
        }
        let mut validated = Vec::with_capacity(parts.len());
        for part in parts {
            let ctx = self.context(&part.manifest).await?;
            let whole = part
                .filter
                .as_ref()
                .map(|filter| json!({ "bool": { "must": [query], "filter": [**filter] } }));
            let (whole, scripts) = (whole.unwrap_or_else(|| query.clone()), scripts.clone());
            let other_names = self.other_names(&part.manifest, std::iter::once(&whole)).await?;
            let nearest = Clauses::Unasked;
            let (building, occasion) =
                (ctx.clone(), Occasion { scripts, nearest, other_names, ..Occasion::now() });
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
        Ok(Validation::By(validated))
    }
}
