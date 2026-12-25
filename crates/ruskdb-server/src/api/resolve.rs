//! What names stand for, and what the fields of indexes are.

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, FieldMapping, Kind, METADATA, Mapping, TIMESTAMP};
use ruskdb_metastore::names::{aliases_of, date_name, matches};
use ruskdb_metastore::{Access, Expand, Stream, now_ms};
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::options::{Params, expand, flag};
use crate::Node;

const MODES: &[&str] = &[
    "standard",
    "time_series",
    "logsdb",
    "lookup",
    "columnar",
    "logsdb_columnar",
    "vectordb_document",
    "vectordb_columnar",
];

/// `GET /_resolve/index/{name}`: the indexes, aliases and data streams that an
/// expression names.
pub(super) async fn resolve_index(
    State(node): State<Node>,
    Path(expression): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let expand = expand(&params, Expand::INDEXES)?;
    let modes: Vec<&str> = params.get("mode").into_iter().flat_map(|modes| modes.split(',')).collect();
    if let Some(unknown) = modes.iter().find(|mode| !MODES.contains(mode)) {
        return Err(Error::invalid(format!(
            "[{unknown}] is an invalid index mode, valid modes are: [{}]",
            MODES.join(",")
        ))
        .into());
    }
    let staleness = node.config.search.manifest_staleness;
    let metastore = &node.metastore;
    // Says what is wrong with the expression.
    metastore.resolve(&expression, &expand, staleness).await?;
    let everything = metastore.find("*", &Expand::EVERYTHING, staleness).await?;
    let (aliases, streams) = (metastore.aliases(staleness).await?, metastore.streams(staleness).await?);
    let mut members: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    let mut hidden: BTreeSet<String> = BTreeSet::new();
    for manifest in &everything {
        for (name, alias) in aliases_of(&aliases, manifest) {
            if alias.is_hidden == Some(true) {
                hidden.insert(name.clone());
            }
            members.entry(name).or_default().push(&manifest.config.name);
        }
    }
    for (stream, about) in streams.iter() {
        for (name, _) in aliases.of(stream, &about.id) {
            let indexes = about.indexes.iter().map(|backing| backing.index.as_str());
            members.entry(name.to_string()).or_default().extend(indexes);
        }
    }
    let mut chosen: BTreeMap<&str, &Stream> = BTreeMap::new();

    let (mut indexes, mut named) = (BTreeSet::new(), BTreeSet::new());
    for part in expression.split(',') {
        let (exclude, part) = match part.strip_prefix('-') {
            Some(part) => (true, part),
            None => (false, part),
        };
        let name = date_name(part, now_ms())?;
        let name = if name == "_all" { "*" } else { &*name };
        let is_pattern = name.contains('*');
        if exclude {
            indexes.retain(|index: &&str| !matches(name, index));
            named.retain(|alias: &&String| !matches(name, alias));
            chosen.retain(|stream, _| !matches(name, stream));
            continue;
        }
        let dotted = name.starts_with('.');
        for manifest in everything.iter().filter(|manifest| matches(name, &manifest.config.name)) {
            let config = &manifest.config;
            let state = if config.closed { expand.closed } else { expand.open };
            if !is_pattern || state && (expand.hidden || dotted || !config.is_hidden()) {
                indexes.insert(&config.name);
            }
        }
        for (stream, about) in streams.iter().filter(|(stream, _)| matches(name, stream)) {
            if !is_pattern || expand.hidden || !about.hidden || (dotted && stream.starts_with('.')) {
                chosen.insert(stream, about);
            }
        }
        for alias in members.keys().filter(|alias| matches(name, alias)) {
            if !is_pattern || expand.hidden || !hidden.contains(alias) {
                named.insert(alias);
            }
        }
    }
    if !modes.is_empty() && !modes.contains(&"standard") {
        indexes.clear();
    }
    let indexes: Vec<Value> = everything
        .iter()
        .filter(|manifest| indexes.contains(manifest.config.name.as_str()))
        .map(|manifest| {
            let config = &manifest.config;
            let mut attributes = vec![if config.closed { "closed" } else { "open" }];
            if config.is_hidden() {
                attributes.insert(0, "hidden");
            }
            let mut out = json!({ "name": config.name, "attributes": attributes, "mode": "standard" });
            let aliases: Vec<String> = aliases_of(&aliases, manifest).into_keys().collect();
            if !aliases.is_empty() {
                out["aliases"] = aliases.into();
            }
            if let Some((stream, _)) = streams.of(&config.name) {
                out["data_stream"] = stream.into();
            }
            out
        })
        .collect();
    let named: Vec<Value> =
        named.into_iter().map(|alias| json!({ "name": alias, "indices": members[alias] })).collect();
    let chosen = chosen.into_iter().map(|(name, stream)| {
        let indexes: Vec<&str> = stream.indexes.iter().map(|backing| backing.index.as_str()).collect();
        json!({ "name": name, "backing_indices": indexes, "timestamp_field": TIMESTAMP })
    });
    let chosen: Vec<Value> = chosen.collect();
    Ok(Json(json!({ "indices": indexes, "aliases": named, "data_streams": chosen })))
}

/// What holds for a field where its mapping says nothing.
fn with_defaults(field: &FieldMapping, described: &mut Value) {
    let Some(described) = described.as_object_mut() else { return };
    let mut set = |name: &str, value: Value| {
        described.entry(name).or_insert(value);
    };
    match field.kind {
        Kind::Alias => return,
        Kind::Text => {
            set("analyzer", "default".into());
            set("norms", true.into());
        }
        kind => set("doc_values", kind.has_column().into()),
    }
    set("index", true.into());
    set("store", false.into());
}

/// Calls `visit` with the full name of every field that is no object.
fn each_field<'a>(
    fields: &'a BTreeMap<String, FieldMapping>,
    before: &str,
    visit: &mut impl FnMut(String, &'a str, &'a FieldMapping),
) {
    for (name, field) in fields {
        let path = format!("{before}{name}");
        let inside = format!("{path}.");
        if !matches!(field.kind, Kind::Object | Kind::Nested) {
            visit(path, name, field);
        }
        each_field(&field.properties, &inside, visit);
        each_field(&field.fields, &inside, visit);
    }
}

fn describe_fields(mapping: &Mapping, names: &[&str], defaults: bool) -> Value {
    let wanted = |path: &str| names.iter().any(|name| matches(name, path));
    let mut out = Map::new();
    for name in METADATA.iter().filter(|name| wanted(name)) {
        out.insert(name.to_string(), json!({ "full_name": name, "mapping": {} }));
    }
    each_field(&mapping.properties, "", &mut |path, name, field| {
        if wanted(&path) {
            let mut described = json!(field);
            if defaults {
                with_defaults(field, &mut described);
            }
            let last = name.rsplit('.').next().unwrap_or(name);
            let described = json!({ "full_name": path, "mapping": { last: described } });
            out.insert(path, described);
        }
    });
    Value::Object(out)
}

/// `GET /{index}/_mapping/field/{fields}`.
pub(super) async fn field_mapping(
    State(node): State<Node>,
    Path((index, fields)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    let names: Vec<&str> = fields.split(',').map(str::trim).collect();
    let expand = expand(&params, Expand::INDEXES)?;
    let staleness = node.config.search.manifest_staleness;
    let mut out = Map::new();
    for manifest in node.metastore.find(&index, &expand, staleness).await? {
        manifest.check(Access::ReadMetadata)?;
        let fields = describe_fields(&manifest.config.mapping, &names, flag(&params, "include_defaults"));
        out.insert(manifest.config.name.clone(), json!({ "mappings": fields }));
    }
    Ok((StatusCode::OK, Json(Value::Object(out))).into_response())
}

/// `GET /_mapping/field/{fields}`: of every index.
pub(super) async fn field_mapping_all(
    state: State<Node>,
    Path(fields): Path<String>,
    params: Query<Params>,
) -> ApiResult<Response> {
    field_mapping(state, Path(("_all".into(), fields)), params).await
}
