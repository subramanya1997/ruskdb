//! What names stand for, and what the fields of indexes are.

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, FieldMapping, Kind, METADATA, Mapping, Problem, TIMESTAMP};
use ruskdb_metastore::names::{aliases_of, date_name, matches, row_of};
use ruskdb_metastore::{Access, Expand, Manifest, Row, Stream, now_ms};
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::error::describe;
use super::options::{Params, expand, flag};
use crate::Node;
use crate::units::parse_time;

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

/// `GET /_remote/info`. No other cluster can be registered.
pub(super) async fn remote_clusters() -> Json<Value> {
    Json(json!({}))
}

/// `GET /_resolve/cluster`: about the other clusters this one can search,
/// which are none.
pub(super) async fn no_cluster(Query(params): Query<Params>) -> ApiResult {
    let options = ["ignore_unavailable", "allow_no_indices", "expand_wildcards", "ignore_throttled"];
    let given: Vec<&str> = options.into_iter().filter(|name| params.contains_key(*name)).collect();
    if !given.is_empty() {
        return Err(Error::invalid(format!(
            "No index options are allowed on _resolve/cluster when no index expression is specified, but \
             received: [{}]",
            given.join(", ")
        ))
        .into());
    }
    Ok(Json(json!({})))
}

/// `GET /_resolve/cluster/{name}`: whether a search for these indexes would
/// find any, on this cluster and on others.
pub(super) async fn resolve_cluster(
    State(node): State<Node>,
    Path(expression): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    if let Some(timeout) = params.get("timeout") {
        parse_time("timeout", timeout)?;
    }
    let mut here = Vec::new();
    for part in expression.split(',') {
        // Dates may have a colon in them, for the time zone.
        match part.split_once(':').filter(|_| !part.trim_start_matches('-').starts_with('<')) {
            None => here.push(part),
            Some((cluster, _)) if cluster.contains('*') || cluster.starts_with('-') => {}
            Some((cluster, _)) => {
                let reason = format!("no such remote cluster: [{cluster}]");
                return Err(Error::from(Problem::new(404, "no_such_remote_cluster_exception", reason)).into());
            }
        }
    }
    if here.is_empty() {
        return Ok(Json(json!({})));
    }
    let expand = expand(&params, Expand::INDEXES)?;
    let staleness = node.config.search.manifest_staleness;
    let mut out = json!({ "connected": true, "skip_unavailable": false });
    match node.metastore.find(&here.join(","), &expand, staleness).await {
        Ok(found) => {
            let is_open = found.iter().any(|manifest| !manifest.config.closed);
            out["matching_indices"] =
                (is_open || names_others(&node, &here.join(","), &expand).await?).into();
            out["version"] = json!({ "number": node.version(), "build_flavor": "ruskdb" });
        }
        Err(error @ Error::NotFound(_)) => out["error"] = describe(&error).reason.into(),
        Err(error) => return Err(error.into()),
    }
    Ok(Json(json!({ "(local)": out })))
}

/// Whether an expression names an alias or a data stream. They count even if
/// wildcards are not to find the indexes behind them.
async fn names_others(node: &Node, expression: &str, expand: &Expand) -> Result<bool, Error> {
    let staleness = node.config.search.manifest_staleness;
    let (aliases, streams) =
        (node.metastore.aliases(staleness).await?, node.metastore.streams(staleness).await?);
    let mut others: Vec<(&str, bool)> = Vec::new();
    for (name, members) in aliases.iter() {
        others.push((name, members.iter().any(|member| member.alias.is_hidden == Some(true))));
    }
    others.extend(streams.iter().map(|(name, stream)| (name, stream.hidden)));
    let mut named = BTreeSet::new();
    for part in expression.split(',') {
        let (exclude, part) = part.strip_prefix('-').map_or((false, part), |part| (true, part));
        let name = date_name(row_of(part)?.0, now_ms())?;
        let name = if name == "_all" { "*" } else { &*name };
        if exclude {
            named.retain(|other: &&str| !matches(name, other));
            continue;
        }
        let shows_hidden = |other: &str| {
            !name.contains('*') || expand.hidden || (name.starts_with('.') && other.starts_with('.'))
        };
        let found =
            others.iter().filter(|(other, hidden)| matches(name, other) && (!hidden || shows_hidden(other)));
        named.extend(found.map(|(other, _)| *other));
    }
    Ok(!named.is_empty())
}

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
    let mut members: BTreeMap<(String, Row), Vec<&str>> = BTreeMap::new();
    let mut hidden: BTreeSet<String> = BTreeSet::new();
    for manifest in &everything {
        for (name, alias) in aliases_of(&aliases, manifest) {
            if alias.is_hidden == Some(true) {
                hidden.insert(name.clone());
            }
            members.entry((name, Row::Data)).or_default().push(&manifest.config.name);
        }
    }
    for (stream, about) in streams.iter() {
        for (name, _) in aliases.of(stream, &about.id) {
            for row in [Row::Data, Row::Failures] {
                let indexes = about.row(row).iter().map(|backing| backing.index.as_str());
                members.entry((name.to_string(), row)).or_default().extend(indexes);
            }
        }
    }
    let fits = |manifest: &Manifest| modes.is_empty() || modes.contains(&manifest.config.mode().name());
    let left_out = everything.iter().filter(|manifest| !fits(manifest));
    let left_out: BTreeSet<&str> = left_out.map(|manifest| &*manifest.config.name).collect();
    if !modes.is_empty() {
        members.values_mut().for_each(|indexes| indexes.retain(|index| !left_out.contains(index)));
        members.retain(|_, indexes| !indexes.is_empty());
    }
    let mut chosen: BTreeMap<(&str, Row), &Stream> = BTreeMap::new();

    let (mut indexes, mut named) = (BTreeSet::new(), BTreeSet::new());
    for part in expression.split(',') {
        let (exclude, part) = match part.strip_prefix('-') {
            Some(part) => (true, part),
            None => (false, part),
        };
        let (part, row) = row_of(part)?;
        let name = date_name(part, now_ms())?;
        let name = if name == "_all" { "*" } else { &*name };
        let is_pattern = name.contains('*');
        if exclude {
            if row == Row::Data {
                indexes.retain(|index: &&str| !matches(name, index));
            }
            named.retain(|(alias, of): &&(String, Row)| *of != row || !matches(name, alias));
            chosen.retain(|(stream, of), _| *of != row || !matches(name, stream));
            continue;
        }
        let dotted = name.starts_with('.');
        // Only data streams have failures.
        let plain = everything.iter().filter(|_| row == Row::Data);
        for manifest in plain.filter(|manifest| matches(name, &manifest.config.name)) {
            let config = &manifest.config;
            let state = if config.closed { expand.closed } else { expand.open };
            if !is_pattern || state && (expand.hidden || dotted || !config.is_hidden()) {
                indexes.insert(&config.name);
            }
        }
        for (stream, about) in streams.iter().filter(|(stream, _)| matches(name, stream)) {
            if !is_pattern || expand.hidden || !about.hidden || (dotted && stream.starts_with('.')) {
                chosen.insert((stream, row), about);
            }
        }
        for known in members.keys().filter(|(alias, of)| *of == row && matches(name, alias)) {
            if !is_pattern || expand.hidden || !hidden.contains(&known.0) {
                named.insert(known);
            }
        }
    }
    let indexes: Vec<Value> = everything
        .iter()
        .filter(|manifest| indexes.contains(manifest.config.name.as_str()))
        .filter(|manifest| fits(manifest))
        .map(|manifest| {
            let config = &manifest.config;
            let mut attributes = vec![if config.closed { "closed" } else { "open" }];
            if config.is_hidden() {
                attributes.insert(0, "hidden");
            }
            let mut out =
                json!({ "name": config.name, "attributes": attributes, "mode": config.mode().name() });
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
        named.into_iter().map(|known| json!({ "name": known.0, "indices": members[known] })).collect();
    let chosen = chosen.into_iter().filter_map(|((name, row), stream)| {
        let indexes = stream.row(row).iter().map(|backing| backing.index.as_str());
        let indexes: Vec<&str> = indexes.filter(|index| !left_out.contains(index)).collect();
        let is_there = modes.is_empty() || !indexes.is_empty();
        is_there.then(|| json!({ "name": name, "backing_indices": indexes, "timestamp_field": TIMESTAMP }))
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
        Kind::Alias | Kind::ConstantKeyword => return,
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
        if !field.kind.is_object() {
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
            let described = json!({ "full_name": path, "mapping": { name: described } });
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
