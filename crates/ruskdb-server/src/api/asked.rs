//! What a client asked for: the options in the URL and the body.

use axum::body::Bytes;
use axum::extract::{FromRequest, Query, Request};
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Result};
use ruskdb_metastore::Expand;
use ruskdb_search::{Params, Scope};
use serde_json::Value;

use super::{ApiError, json_body, options, search_body};

/// A request to an endpoint that searches.
pub(super) struct Asked {
    pub path: String,
    pub params: Params,
    pub body: Bytes,
}

impl<S: Send + Sync> FromRequest<S> for Asked {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Response> {
        let params = match request.uri().query() {
            None | Some("") => Params::default(),
            Some(_) => match Query::<Vec<(String, String)>>::try_from_uri(request.uri()) {
                Ok(given) => Params::new(given.0),
                Err(_) => return Err(ApiError(Error::invalid("malformed query string")).into_response()),
            },
        };
        let path = request.uri().path().to_string();
        let body = Bytes::from_request(request, state).await.map_err(IntoResponse::into_response)?;
        Ok(Self { path, params, body }.with_source())
    }
}

impl Asked {
    /// Clients that cannot send a body with a GET put it in the URL.
    fn with_source(mut self) -> Self {
        if self.body.is_empty()
            && let Some(source) = self.params.text("source")
        {
            self.body = Bytes::from(source.to_string());
        }
        self
    }

    /// Refuses options in the URL that the endpoint does not have.
    pub fn allow(&self, known: &[&[&str]]) -> Result<()> {
        if self.params.is_empty() {
            return Ok(());
        }
        self.params.allow(&self.path, known)
    }

    /// The options in the URL that make a query, which only those may have
    /// that send none in the body.
    pub fn uri_query(&self) -> &'static [&'static str] {
        if self.body.is_empty() { Params::URI_QUERY } else { &[] }
    }

    /// The indexes meant by an expression in the path.
    pub fn scope<'a>(&self, expression: &'a str) -> Result<Scope<'a>> {
        Ok(Scope { expression, expand: expand(&self.params, Expand::DOCUMENTS)? })
    }

    /// The body, which may be empty.
    pub fn json(&self) -> Result<Value> {
        json_body(&self.body)
    }

    /// The same for one that is a search or has one in it.
    pub fn search(&self) -> Result<Value> {
        search_body(&self.body)
    }
}

/// What patterns match and what may be missing, see [`options::expand`].
pub(super) fn expand(params: &Params, usual: Expand) -> Result<Expand> {
    let asked =
        Params::INDICES.iter().filter_map(|name| Some((name.to_string(), params.get(name)?.to_string())));
    options::expand(&asked.collect(), usual)
}
