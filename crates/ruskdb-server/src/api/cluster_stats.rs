//! `GET /_cluster/stats`: all indexes together, and the node that answers.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use ruskdb_analysis::SynonymSources;
use ruskdb_common::{AnalysisConfig, DenseVector, FieldMapping, KeptSource, Mapping};
use ruskdb_metastore::{Manifest, now_ms};
use serde_json::{Map, Value, json};

use super::cluster::CLUSTER_NAME;
use super::options::{Params, flag};
use super::stats::Wanted;
use super::{ApiResult, node_stats, nodes};
use crate::units::add_readable;
use crate::{Node, machine};

/// Calls `see` for every field, object and sub-field, with its full name.
fn every_field<'a>(mapping: &'a Mapping, see: &mut impl FnMut(&str, &'a FieldMapping)) {
    fn walk<'a>(
        fields: &'a BTreeMap<String, FieldMapping>,
        path: &mut String,
        see: &mut impl FnMut(&str, &'a FieldMapping),
    ) {
        let before = path.len();
        for (name, field) in fields {
            if before > 0 {
                path.push('.');
            }
            path.push_str(name);
            see(path, field);
            walk(&field.fields, path, see);
            walk(&field.properties, path, see);
            path.truncate(before);
        }
    }
    walk(&mapping.properties, &mut String::new(), see);
}

/// What a mapping comes to in memory.
pub(super) struct Weight {
    pub fields: usize,
    /// About, as nobody counts what is allocated.
    pub bytes: usize,
}

impl Weight {
    pub(super) fn of(mapping: &Mapping) -> Self {
        let option = size_of::<(String, Value)>();
        let mut bytes = mapping.options.len() * option;
        every_field(mapping, &mut |path, field| {
            bytes += path.len() + size_of::<(String, FieldMapping)>() + field.options.len() * option;
        });
        for (name, field) in mapping.runtime() {
            let script = Script::of(field.get("script")).map_or(0, |script| script.source.len());
            bytes += name.len() + size_of::<(String, Value)>() + script;
        }
        Self { fields: mapping.num_fields(), bytes }
    }
}

/// How often something is there, and in how many indexes.
#[derive(Default)]
struct Seen {
    count: u64,
    indexes: u64,
    last: Option<usize>,
}

impl Seen {
    /// Indexes come one after the other.
    fn add(&mut self, index: usize) {
        self.count += 1;
        if self.last != Some(index) {
            (self.indexes, self.last) = (self.indexes + 1, Some(index));
        }
    }

    fn describe(&self) -> Map<String, Value> {
        let counts = [("count", self.count), ("index_count", self.indexes)];
        counts.into_iter().map(|(name, n)| (name.to_string(), n.into())).collect()
    }
}

/// The same for everything of a kind, by name.
#[derive(Default)]
struct Census<'a>(BTreeMap<&'a str, Seen>);

impl<'a> Census<'a> {
    fn add(&mut self, index: usize, name: &'a str) {
        self.0.entry(name).or_default().add(index);
    }

    fn list(&self) -> Value {
        let one = |(name, seen): (&&str, &Seen)| {
            let mut out = seen.describe();
            out.insert("name".into(), (*name).into());
            Value::Object(out)
        };
        self.0.iter().map(one).collect()
    }
}

/// The script of a field of either sort.
struct Script<'a> {
    lang: &'a str,
    source: &'a str,
}

impl<'a> Script<'a> {
    fn of(script: Option<&'a Value>) -> Option<Self> {
        let script = script?;
        let source = script.as_str().or_else(|| script.get("source")?.as_str())?;
        Some(Self { lang: script.get("lang").and_then(Value::as_str).unwrap_or("painless"), source })
    }
}

#[derive(Default)]
struct Scripts<'a> {
    count: u64,
    langs: BTreeSet<&'a str>,
    /// Lines, characters, and how often the source and the columns of a
    /// document are named: the most of one script, and of all of them.
    sizes: [(usize, usize); 4],
}

impl<'a> Scripts<'a> {
    fn add(&mut self, script: &Script<'a>) {
        self.count += 1;
        self.langs.insert(script.lang);
        let source = script.source;
        let named = |name: &str| source.matches(name).count();
        let sizes = [
            source.lines().count(),
            source.encode_utf16().count(),
            named("params._source"),
            named("doc[") + named("doc."),
        ];
        for ((most, total), size) in self.sizes.iter_mut().zip(sizes) {
            (*most, *total) = ((*most).max(size), *total + size);
        }
    }

    fn describe(&self, out: &mut Map<String, Value>) {
        out.insert("lang".into(), json!(self.langs));
        for (what, (most, total)) in ["lines", "chars", "source", "doc"].into_iter().zip(self.sizes) {
            out.insert(format!("{what}_max"), most.into());
            out.insert(format!("{what}_total"), total.into());
        }
    }
}

#[derive(Default)]
struct RuntimeType<'a> {
    seen: Seen,
    without_script: u64,
    /// That have the name of a field of the mapping, which nobody sees then.
    shadowing: u64,
    scripts: Scripts<'a>,
}

/// What fields of vectors have in common, for their entry among the types.
fn describe_vectors(entry: &mut Map<String, Value>, fields: &[&FieldMapping]) {
    let vectors: Vec<(&FieldMapping, DenseVector)> =
        fields.iter().filter_map(|field| Some((*field, DenseVector::of(field)?))).collect();
    let indexed = || vectors.iter().filter(|(_, vector)| vector.indexed);
    let count = |names: &mut dyn Iterator<Item = String>| {
        let mut all: BTreeMap<String, u64> = BTreeMap::new();
        names.for_each(|name| *all.entry(name).or_default() += 1);
        json!(all)
    };
    let ways = &mut vectors.iter().map(|(field, vector)| match field.options.get("index_options") {
        _ if !vector.indexed => "not_indexed".to_string(),
        Some(index) => index["type"].as_str().unwrap_or("hnsw").to_string(),
        None => "hnsw".to_string(),
    });
    // -1 as long as no document has told any.
    let dims = || indexed().filter_map(|(_, vector)| vector.dims);
    let or_none = |dims: Option<usize>| dims.map_or(json!(-1), |dims| json!(dims));
    let similarities = &mut indexed().map(|(_, vector)| vector.similarity.name().to_string());
    let elements = &mut vectors.iter().map(|(_, vector)| vector.element.name().to_string());
    for (name, value) in [
        ("indexed_vector_count", json!(indexed().count())),
        ("indexed_vector_dim_min", or_none(dims().min())),
        ("indexed_vector_dim_max", or_none(dims().max())),
        ("vector_index_type_count", count(ways)),
        ("vector_similarity_type_count", count(similarities)),
        ("vector_element_type_count", count(elements)),
    ] {
        entry.insert(name.into(), value);
    }
}

/// What the mappings of all indexes have in them.
fn mappings<'a>(all: impl Iterator<Item = &'a Mapping>) -> Value {
    let mut types: BTreeMap<&str, (Seen, Scripts)> = BTreeMap::new();
    let mut runtime: BTreeMap<&str, RuntimeType> = BTreeMap::new();
    let mut vectors = Vec::new();
    // Many indexes have the same mapping.
    let mut distinct = HashSet::new();
    let (mut total, mut total_distinct, mut bytes) = (0, 0, 0);
    for (index, mapping) in all.enumerate() {
        let before = total;
        let mut names = HashSet::new();
        let has_runtime = mapping.runtime().next().is_some();
        every_field(mapping, &mut |path, field| {
            total += 1;
            let (seen, scripts) = types.entry(field.kind.name()).or_default();
            seen.add(index);
            if let Some(script) = Script::of(field.options.get("script")) {
                scripts.add(&script);
            }
            if field.kind.name() == "dense_vector" {
                vectors.push(field);
            }
            if has_runtime {
                names.insert(path.to_string());
            }
        });
        for (name, field) in mapping.runtime() {
            let entry = runtime.entry(field["type"].as_str().unwrap_or("keyword")).or_default();
            entry.seen.add(index);
            entry.shadowing += u64::from(names.contains(name));
            match Script::of(field.get("script")) {
                Some(script) => entry.scripts.add(&script),
                None => entry.without_script += 1,
            }
        }
        let text = json!(mapping).to_string();
        let size = text.len();
        if total + mapping.runtime().count() > before && distinct.insert(text) {
            (total_distinct, bytes) = (total_distinct + total - before, bytes + size);
        }
    }
    let types = types.into_iter().map(|(name, (seen, scripts))| {
        let mut out = seen.describe();
        out.insert("name".into(), name.into());
        out.insert("script_count".into(), scripts.count.into());
        if scripts.count > 0 {
            scripts.describe(&mut out);
        }
        if name == "dense_vector" {
            describe_vectors(&mut out, &vectors);
        }
        Value::Object(out)
    });
    let runtime = runtime.into_iter().map(|(name, entry)| {
        let mut out = entry.seen.describe();
        out.insert("name".into(), name.into());
        out.insert("scriptless_count".into(), entry.without_script.into());
        out.insert("shadowed_count".into(), entry.shadowing.into());
        entry.scripts.describe(&mut out);
        Value::Object(out)
    });
    json!({
        "total_field_count": total,
        "total_deduplicated_field_count": total_distinct,
        "total_deduplicated_mapping_size_in_bytes": bytes,
        "field_types": types.collect::<Vec<_>>(),
        "runtime_field_types": runtime.collect::<Vec<_>>(),
    })
}

/// The names in an option that is one of them or a list.
fn names<'a>(definition: &'a Value, option: &str) -> impl Iterator<Item = &'a str> {
    let given = definition.get(option);
    let list = given.and_then(Value::as_array).into_iter().flatten();
    given.filter(|given| given.is_string()).into_iter().chain(list).filter_map(Value::as_str)
}

/// Where indexes have their synonyms from: how many filters or different
/// places of each sort, and in how many indexes.
fn describe_synonyms(all: &[SynonymSources]) -> Value {
    let sort = |count: usize, has: &dyn Fn(&SynonymSources) -> bool| {
        let indexes = all.iter().filter(|one| has(one)).count();
        (indexes > 0).then(|| json!({ "count": count, "index_count": indexes }))
    };
    let distinct = |names: fn(&SynonymSources) -> &BTreeSet<String>| {
        let count = all.iter().flat_map(names).collect::<BTreeSet<_>>().len();
        sort(count, &|one| !names(one).is_empty())
    };
    let sorts = [
        ("inline", sort(all.iter().map(|one| one.inline).sum(), &|one| one.inline > 0)),
        ("paths", distinct(|one| &one.paths)),
        ("sets", distinct(|one| &one.sets)),
    ];
    let sorts = sorts.into_iter().filter_map(|(name, counts)| Some((name.to_string(), counts?)));
    let several = all.iter().map(|one| one.with_several_graphs);
    json!({
        "synonyms": sorts.collect::<Map<_, _>>(),
        "multiple_synonym_graph_filters": {
            "analyzer_count": several.clone().sum::<usize>(),
            "index_count": several.filter(|analyzers| *analyzers > 0).count(),
        },
    })
}

/// How words are made in all indexes: what they define themselves, by its
/// type, and which of the things that come with us they name.
fn analysis<'a>(all: impl Iterator<Item = (&'a AnalysisConfig, &'a Mapping)>) -> Value {
    let [mut char_filters, mut tokenizers, mut filters, mut analyzers]: [Census; 4] = Default::default();
    let [mut own_char_filters, mut own_tokenizers, mut own_filters, mut own_analyzers]: [Census; 4] =
        Default::default();
    let mut synonyms = Vec::new();
    fn kind(definition: &Value) -> Option<&str> {
        definition.get("type").and_then(Value::as_str)
    }
    for (index, (config, mapping)) in all.enumerate() {
        for (defined, types) in [
            (&config.char_filter, &mut own_char_filters),
            (&config.tokenizer, &mut own_tokenizers),
            (&config.filter, &mut own_filters),
        ] {
            defined.values().filter_map(kind).for_each(|kind| types.add(index, kind));
        }
        synonyms.push(SynonymSources::of(config));
        for analyzer in config.analyzer.values() {
            let kind_of_it = kind(analyzer).unwrap_or("custom");
            own_analyzers.add(index, kind_of_it);
            if kind_of_it != "custom" {
                continue;
            }
            for (option, defined, named) in [
                ("char_filter", &config.char_filter, &mut char_filters),
                ("tokenizer", &config.tokenizer, &mut tokenizers),
                ("filter", &config.filter, &mut filters),
            ] {
                let from_us = names(analyzer, option).filter(|name| !defined.contains_key(*name));
                from_us.for_each(|name| named.add(index, name));
            }
        }
        every_field(mapping, &mut |_, field| {
            for option in ["analyzer", "search_analyzer", "search_quote_analyzer"] {
                if let Some(name) = field.text(option).filter(|name| !config.analyzer.contains_key(*name)) {
                    analyzers.add(index, name);
                }
            }
        });
    }
    let mut out = describe_synonyms(&synonyms);
    let types = json!({
        "char_filter_types": own_char_filters.list(),
        "tokenizer_types": own_tokenizers.list(),
        "filter_types": own_filters.list(),
        "analyzer_types": own_analyzers.list(),
        "built_in_char_filters": char_filters.list(),
        "built_in_tokenizers": tokenizers.list(),
        "built_in_filters": filters.list(),
        "built_in_analyzers": analyzers.list(),
    });
    if let (Value::Object(out), Value::Object(types)) = (&mut out, types) {
        out.extend(types);
    }
    out
}

/// How many indexes keep the source of their documents in which way.
fn source_modes(all: &[Arc<Manifest>]) -> Map<String, Value> {
    let mut modes: BTreeMap<&str, u64> = BTreeMap::new();
    for manifest in all {
        let mode = match KeptSource::of(&manifest.config) {
            KeptSource::Nothing => "disabled",
            KeptSource::Synthetic => "synthetic",
            KeptSource::Whole | KeptSource::Part(_) => "stored",
        };
        *modes.entry(mode).or_default() += 1;
    }
    modes.into_iter().map(|(mode, count)| (mode.to_string(), count.into())).collect()
}

/// Searches of other clusters, of which there are none.
fn other_clusters() -> Value {
    let took = json!({ "max": 0, "avg": 0, "p90": 0 });
    json!({ "_search": {
        "total": 0,
        "success": 0,
        "skipped": 0,
        "took": took,
        "took_mrt_true": took,
        "took_mrt_false": took,
        "remotes_per_search_max": 0,
        "remotes_per_search_avg": 0.0,
        "failure_reasons": {},
        "features": {},
        "clients": {},
        "clusters": {},
    } })
}

fn process() -> Value {
    let process = machine::process();
    let mut out = json!({});
    if let Some(open) = process.open_files {
        out["open_file_descriptors"] = json!({ "min": open, "max": open, "avg": open });
    }
    out
}

pub(super) async fn stats(State(node): State<Node>, Query(params): Query<Params>) -> ApiResult {
    let (found, damaged) = node.survey_all().await?;
    let all = node.tally_of(&found);
    let count = found.len();
    // Every index is one shard, stored once.
    let same = json!({ "min": 1, "max": 1, "avg": 1.0 });
    let shards = match count {
        0 => json!({}),
        _ => json!({
            "total": count,
            "primaries": count,
            "replication": 0.0,
            "index": {
                "shards": same,
                "primaries": same,
                "replication": { "min": 0.0, "max": 0.0, "avg": 0.0 },
            },
        }),
    };
    let configs = || found.iter().map(|manifest| &manifest.config);
    let is_well = damaged.is_empty() && configs().all(|config| config.closed || config.unusable.is_none());
    let mut mappings = mappings(configs().map(|config| &config.mapping));
    mappings["source_modes"] = source_modes(&found).into();
    let mut indices = json!({
        "count": count,
        "shards": shards,
        "mappings": mappings,
        "analysis": analysis(configs().map(|config| (&config.analysis, &config.mapping))),
    });
    let every = Wanted::everything().describe(&all);
    for name in ["docs", "store", "fielddata", "query_cache", "completion", "segments"] {
        indices[name] = every[name].clone();
    }
    for name in ["dense_vector", "sparse_vector"] {
        indices[name] = json!({ "value_count": every[name]["value_count"] });
    }
    let mut out = json!({
        "_nodes": { "total": 1, "successful": 1, "failed": 0 },
        "cluster_name": CLUSTER_NAME,
        "cluster_uuid": node.cluster_uuid().await,
        "timestamp": now_ms(),
        "status": if is_well { "green" } else { "red" },
        "indices": indices,
        "nodes": {
            "count": {
                "total": 1, "coordinating_only": 0, "data": 1, "ingest": 1, "master": 1, "voting_only": 0,
            },
            "versions": [node.version()],
            "os": nodes::operating_system(),
            "process": process(),
            "plugins": [],
            // Nodes neither look for each other nor talk to each other.
            "network_types": { "transport_types": {}, "http_types": { "hyper": 1 } },
            "discovery_types": { "none": 1 },
            "packaging_types": [{ "flavor": "ruskdb", "type": "unknown", "count": 1 }],
            "indexing_pressure": node_stats::writes(&node),
        },
        "ccs": other_clusters(),
    });
    if let Some(space) = node_stats::space(&node) {
        out["nodes"]["fs"] = space;
    }
    if flag(&params, "human") {
        add_readable(&mut out);
    }
    Ok(Json(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(body: Value) -> Mapping {
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn mappings_are_counted_by_index() {
        let one = json!({
            "runtime": {
                "a": { "type": "keyword" },
                "r": { "type": "keyword", "script": { "source": "emit(doc['a'].value);\nemit(params._source.x)" } },
                "s": { "type": "long", "script": "emit(doc.size() + doc['a'].size())" },
            },
            "properties": {
                "a": { "type": "text", "fields": { "k": { "type": "keyword" } } },
                "o": { "properties": { "l": { "type": "long", "script": { "source": "emit(1)" } } } },
                "v": { "type": "alias", "path": "a" },
            },
        });
        let other = json!({ "properties": { "a": { "type": "keyword" }, "b": { "type": "keyword" } } });
        let all = [mapping(one.clone()), mapping(json!({})), mapping(other), mapping(one)];
        let counted = mappings(all.iter());
        assert_eq!(
            (&counted["total_field_count"], &counted["total_deduplicated_field_count"]),
            (&json!(12), &json!(7))
        );
        let size: usize = [0, 2].iter().map(|at| json!(all[*at]).to_string().len()).sum();
        assert_eq!(counted["total_deduplicated_mapping_size_in_bytes"], size);
        assert_eq!(
            counted["field_types"],
            json!([
                { "name": "alias", "count": 2, "index_count": 2, "script_count": 0 },
                { "name": "keyword", "count": 4, "index_count": 3, "script_count": 0 },
                {
                    "name": "long", "count": 2, "index_count": 2, "script_count": 2, "lang": ["painless"],
                    "lines_max": 1, "lines_total": 2, "chars_max": 7, "chars_total": 14,
                    "source_max": 0, "source_total": 0, "doc_max": 0, "doc_total": 0,
                },
                { "name": "object", "count": 2, "index_count": 2, "script_count": 0 },
                { "name": "text", "count": 2, "index_count": 2, "script_count": 0 },
            ])
        );
        assert_eq!(
            counted["runtime_field_types"],
            json!([
                {
                    "name": "keyword", "count": 4, "index_count": 2, "scriptless_count": 2, "shadowed_count": 2,
                    "lang": ["painless"], "lines_max": 2, "lines_total": 4, "chars_max": 44, "chars_total": 88,
                    "source_max": 1, "source_total": 2, "doc_max": 1, "doc_total": 2,
                },
                {
                    "name": "long", "count": 2, "index_count": 2, "scriptless_count": 0, "shadowed_count": 0,
                    "lang": ["painless"], "lines_max": 1, "lines_total": 2, "chars_max": 34, "chars_total": 68,
                    "source_max": 0, "source_total": 0, "doc_max": 2, "doc_total": 4,
                },
            ])
        );
        assert_eq!((Weight::of(&all[0]).fields, Weight::of(&all[1]).bytes), (8, 0));
        assert!(Weight::of(&all[0]).bytes > Weight::of(&all[2]).bytes);
    }

    #[test]
    fn analysis_tells_what_is_defined_from_what_is_there() {
        let config: AnalysisConfig = serde_json::from_value(json!({
            "char_filter": { "c": { "type": "mapping", "mappings": ["a=>b"] } },
            "filter": {
                "one": { "type": "synonym_graph", "synonyms": ["a, b"] },
                "two": { "type": "synonym_graph", "synonyms_path": "x" },
                "three": { "type": "stop" },
            },
            "analyzer": {
                "mine": {
                    "tokenizer": "standard", "char_filter": "html_strip",
                    "filter": ["lowercase", "one", "two", "trim", "lowercase"],
                },
                "yours": { "type": "standard" },
            },
        }))
        .unwrap();
        let fields = mapping(json!({ "properties": {
            "a": { "type": "text", "analyzer": "mine", "search_analyzer": "french" },
            "b": { "type": "text", "analyzer": "french", "fields": { "c": { "type": "text", "analyzer": "simple" } } },
        } }));
        let none = AnalysisConfig::default();
        let counted = analysis([(&none, &fields), (&config, &fields)].into_iter());
        let seen = |name: &str, count: u64, indexes: u64| json!({ "name": name, "count": count, "index_count": indexes });
        for (kind, expected) in [
            ("char_filter_types", json!([seen("mapping", 1, 1)])),
            ("tokenizer_types", json!([])),
            ("filter_types", json!([seen("stop", 1, 1), seen("synonym_graph", 2, 1)])),
            ("analyzer_types", json!([seen("custom", 1, 1), seen("standard", 1, 1)])),
            ("built_in_char_filters", json!([seen("html_strip", 1, 1)])),
            ("built_in_tokenizers", json!([seen("standard", 1, 1)])),
            ("built_in_filters", json!([seen("lowercase", 2, 1), seen("trim", 1, 1)])),
            // One of them has no definition in the first index.
            ("built_in_analyzers", json!([seen("french", 4, 2), seen("mine", 1, 1), seen("simple", 2, 2)])),
            (
                "synonyms",
                json!({ "inline": { "count": 1, "index_count": 1 }, "paths": { "count": 1, "index_count": 1 } }),
            ),
            ("multiple_synonym_graph_filters", json!({ "analyzer_count": 1, "index_count": 1 })),
        ] {
            assert_eq!(counted[kind], expected, "{kind}");
        }
    }

    #[test]
    fn vectors_are_counted_by_what_they_are() {
        let field = |body: Value| serde_json::from_value::<FieldMapping>(body).unwrap();
        let fields = [
            field(json!({ "type": "dense_vector", "index": false, "dims": 900, "element_type": "byte" })),
            field(json!({ "type": "dense_vector" })),
            field(json!({ "type": "text" })),
        ];
        let mut entry = Map::new();
        describe_vectors(&mut entry, &fields.iter().take(1).collect::<Vec<_>>());
        assert_eq!(entry["indexed_vector_dim_max"], -1);
        describe_vectors(&mut entry, &fields.iter().collect::<Vec<_>>());
        assert_eq!(
            Value::Object(entry),
            json!({
                "indexed_vector_count": 1, "indexed_vector_dim_min": -1, "indexed_vector_dim_max": -1,
                "vector_index_type_count": { "hnsw": 1, "not_indexed": 1 },
                "vector_similarity_type_count": { "cosine": 1 },
                "vector_element_type_count": { "byte": 1, "float": 1 },
            })
        );
    }
}
