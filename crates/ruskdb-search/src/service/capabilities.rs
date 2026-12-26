//! Which fields indexes have, and what can be done with them.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use futures::{StreamExt, TryStreamExt};
use ruskdb_common::{
    DOC_COUNT, Error, FieldMapping, Kind, MODE_FIELD, Mapping, Part as FieldPart, Result, glob, java_text,
};
use ruskdb_split::{DocMapper, MappedField, ROUTING_HASH_FIELD, SERIES_FIELD};
use serde_json::{Map, Value, json};
use tantivy::schema::Field;
use tantivy::{Searcher, Term};

use super::{Part, Scope, SearchService, join_err};
use crate::leaf::err;
use crate::nested::levels::levels_of;
use crate::query::NOT_SEARCHED;
use crate::request::RuntimeMappings;

/// Which fields to tell about.
#[derive(Debug, Default)]
pub struct FieldsAsked {
    /// Names and patterns.
    pub names: Vec<String>,
    /// Kinds of fields to leave out, or to keep: `-nested`, `+metadata`.
    pub filters: Vec<String>,
    /// If any are given, only fields of these types.
    pub types: Vec<String>,
    /// Leave out fields that no document has a value for.
    pub only_filled: bool,
    /// Tell in which indexes a field is not mapped.
    pub unmapped: bool,
    /// Only indexes that can have something for this query.
    pub index_filter: Option<Value>,
    /// Fields to add to those of the mappings.
    pub runtime_mappings: Option<RuntimeMappings>,
}

/// What can be done with a field in one index.
#[derive(Debug, Clone, Default, PartialEq)]
struct Capability {
    kind: &'static str,
    metadata: bool,
    searchable: bool,
    aggregatable: bool,
    /// Of what has fields of its own: whether they go by their own names too.
    passthrough: Option<bool>,
    meta: BTreeMap<String, String>,
    /// In an index of time series: whether it tells them apart, or what kind
    /// of measurement it is.
    dimension: bool,
    metric: Option<String>,
}

/// Fields every document has, with their types and whether documents can be
/// sorted by them.
const METADATA: &[(&str, bool)] = &[
    (DOC_COUNT, false),
    ("_id", false),
    ("_ignored", true),
    ("_index", true),
    (MODE_FIELD, true),
    ("_routing", false),
    ("_seq_no", true),
    ("_source", false),
    (ROUTING_HASH_FIELD, true),
    (SERIES_FIELD, true),
    ("_version", true),
];

/// The name of a type that stands for all that can be used the same way.
fn family(kind: Kind) -> &'static str {
    match kind {
        Kind::Wildcard | Kind::ConstantKeyword => "keyword",
        Kind::MatchOnlyText | Kind::AnnotatedText | Kind::SemanticText => "text",
        Kind::TokenCount => "integer",
        Kind::Passthrough => "object",
        kind => kind.name(),
    }
}

impl Capability {
    fn of_object(kind: Kind) -> Self {
        let passthrough = (kind != Kind::Nested).then_some(kind == Kind::Passthrough);
        Self { kind: family(kind), passthrough, ..Self::default() }
    }

    fn of_part(field: &MappedField) -> Self {
        let kind = match field.part {
            Some(FieldPart::Beginnings(_)) => "prefix",
            _ => family(field.kind),
        };
        Self { kind, searchable: field.indexed, ..Self::default() }
    }

    fn of_field(path: &str, mapping: &Mapping, mapper: &DocMapper) -> Option<Self> {
        let field = mapping.get(path)?;
        let mapped = held_by(mapper, path).mapped(path);
        let (searchable, aggregatable) = match mapped {
            Some(mapped) => {
                (mapped.indexed || mapped.fast, mapped.has_column() && field.kind != Kind::Binary)
            }
            None => {
                let unordered = matches!(
                    field.kind,
                    Kind::MatchOnlyText
                        | Kind::SearchAsYouType
                        | Kind::AnnotatedText
                        | Kind::SemanticText
                        | Kind::Completion
                        | Kind::DenseVector
                        | Kind::SparseVector
                        | Kind::RankVectors
                        | Kind::RankFeature
                        | Kind::RankFeatures
                        | Kind::Percolator
                );
                match field.kind {
                    Kind::Binary => (false, false),
                    Kind::Histogram | Kind::ExponentialHistogram => (false, true),
                    _ => (field.flag("index", true), !unordered && field.flag("doc_values", true)),
                }
            }
        };
        let meta = field.options.get("meta").and_then(Value::as_object).into_iter().flatten();
        Some(Self {
            dimension: mapped.is_some_and(|field| field.dimension),
            metric: mapped.and_then(|field| field.metric.clone()),
            kind: family(field.kind),
            searchable,
            aggregatable,
            passthrough: (field.kind == Kind::Flattened).then(|| field.passes_through().is_some()),
            meta: meta.map(|(key, value)| (key.clone(), java_text(value))).collect(),
            ..Self::default()
        })
    }
}

/// The one that knows the field at `path`, which may be in nested objects.
fn held_by<'a>(mapper: &'a DocMapper, path: &str) -> &'a DocMapper {
    mapper.level_around(path).map_or(mapper, |level| &level.mapper)
}

/// Filters, taken apart.
#[derive(Debug, Default)]
struct Filters {
    only_metadata: bool,
    no_metadata: bool,
    no_parents: bool,
    no_nested: bool,
    no_sub_fields: bool,
}

impl Filters {
    fn parse(names: &[String]) -> Result<Self> {
        let mut filters = Self::default();
        for name in names {
            match name.as_str() {
                "+metadata" => filters.only_metadata = true,
                "-metadata" => filters.no_metadata = true,
                "-parent" => filters.no_parents = true,
                "-nested" => filters.no_nested = true,
                "-multifield" => filters.no_sub_fields = true,
                other => return Err(Error::invalid(format!("Unknown field caps filter [{other}]"))),
            }
        }
        Ok(filters)
    }
}

type Fields = BTreeMap<String, Capability>;

/// The objects that a field is in, the innermost first.
fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.rmatch_indices('.').map(|(at, _)| &path[..at])
}

/// The fields of one index that were asked for, without their objects.
fn fields_of(mapping: &Mapping, mapper: &DocMapper, asked: &FieldsAsked, filters: &Filters) -> Fields {
    let named = |path: &str| asked.names.iter().any(|name| glob(name, path));
    let left_out = |name: &str| filters.no_nested && mapper.level_around(mapper.own_name(name)).is_some();
    let typed = |found: &Capability| asked.types.is_empty() || asked.types.iter().any(|t| t == found.kind);
    let mut fields = Fields::new();
    if !filters.no_metadata {
        let has_all = mapper.system_fields().is_some();
        for (name, aggregatable) in METADATA {
            let of_series = matches!(*name, ROUTING_HASH_FIELD | SERIES_FIELD);
            if !named(name)
                || !(has_all || matches!(*name, "_id" | "_index" | "_source"))
                || of_series && mapper.series_column(name).is_none()
            {
                continue;
            }
            let searchable =
                !matches!(*name, "_source" | DOC_COUNT) && !of_series && !NOT_SEARCHED.contains(name);
            let kind = if *name == DOC_COUNT { Kind::Integer.name() } else { name };
            let aggregatable = *aggregatable || *name == "_routing" && mapper.routing().has_column();
            let metadata = true;
            fields.insert(
                name.to_string(),
                Capability { kind, metadata, searchable, aggregatable, ..Capability::default() },
            );
        }
    }
    if !filters.only_metadata {
        // What fields bring along is not in the mapping.
        let all = mapper.all().chain(mapper.levels().iter().flat_map(|level| level.mapper.all()));
        let parts = all.filter(|field| field.part.is_some() && !filters.no_sub_fields);
        for field in parts.filter(|field| named(&field.name) && !left_out(&field.name)) {
            fields.insert(field.name.clone(), Capability::of_part(field));
        }
        for leaf in mapping.leaves() {
            if !named(&leaf.path) || (filters.no_sub_fields && leaf.sub_field) || left_out(&leaf.path) {
                continue;
            }
            if let Some(found) = Capability::of_field(&leaf.path, mapping, mapper) {
                fields.insert(leaf.path, found);
            }
        }
        for (name, own) in mapper.other_names().filter(|(name, _)| named(name) && !left_out(name)) {
            if let Some(found) = Capability::of_field(own, mapping, mapper) {
                // What passes on its keys is the field, not a name for it.
                fields.insert(name.to_owned(), Capability { passthrough: None, ..found });
            }
        }
        fields.extend(runtime_fields(mapper).into_iter().filter(|(path, _)| named(path) && !left_out(path)));
    }
    fields.retain(|_, found| typed(found));
    fields
}

/// The runtime fields, and those with values of another index.
fn runtime_fields(mapper: &DocMapper) -> Fields {
    let mut fields = Fields::new();
    for field in mapper.runtime_fields() {
        let Some(runtime) = &field.runtime else { continue };
        let found = Capability {
            kind: family(field.kind),
            searchable: true,
            aggregatable: true,
            meta: runtime.meta.clone(),
            ..Capability::default()
        };
        fields.insert(field.name.clone(), found);
    }
    for (name, lookup) in mapper.lookups() {
        let kind = Kind::Lookup.name();
        let found = Capability { kind, meta: lookup.meta.clone(), ..Capability::default() };
        fields.insert(name.clone(), found);
    }
    fields
}

fn add_parents(fields: &mut Fields, mapping: &Mapping, mapper: &DocMapper) {
    let mut objects = Fields::new();
    for path in fields.keys().flat_map(|name| parents(mapper.own_name(name))) {
        let holds = |field: &FieldMapping| field.kind.is_object() || field.kind == Kind::Flattened;
        let kind = match mapping.get(path) {
            Some(field) => field.kind,
            // Those made when they are asked for need no object for it.
            None if mapper.mapped(path).is_some() || mapper.lookup(path).is_some() => continue,
            // The beginning of a name with dots or of a key.
            None if parents(path).filter_map(|path| mapping.get(path)).any(holds) => continue,
            None => Kind::Object,
        };
        if kind.is_object() && !objects.contains_key(path) {
            objects.insert(path.to_string(), Capability::of_object(kind));
        }
    }
    fields.extend(objects);
}

/// What shows that a document has a value for a field.
#[derive(Debug, Clone)]
enum Sign {
    /// Anything in its index or column.
    Of(Field),
    /// Its name among those of the fields without a column.
    Listed(Term),
}

/// Where to look for values of a field of these documents or nested objects,
/// by its own name, if it can be known.
fn sign_of(path: &str, mapper: &DocMapper) -> Option<Sign> {
    let listed = |path: &str| {
        let names = mapper.system_fields()?.field_names;
        Some(Sign::Listed(Term::from_field_text(names, path)))
    };
    match path {
        DOC_COUNT => return mapper.doc_count().map(Sign::Of),
        "_ignored" | "_routing" => return mapper.field(path).map(|(field, _)| Sign::Of(field)),
        _ => {}
    }
    // Whichever field has the words has the column.
    let in_column = |name: &str| mapper.indexed(name).is_some_and(|holder| holder.fast);
    match mapper.mapped(path) {
        Some(field) if field.runtime.is_some() => None,
        // Texts may have no words, and do not all have an index.
        Some(field) if field.kept && !in_column(&field.stored_as) => {
            listed(&field.stored_as).or(field.indexed.then_some(Sign::Of(field.field)))
        }
        Some(field) => Some(Sign::Of(field.field)),
        None => match mapper.completion(path) {
            Some(suggested) => Some(Sign::Of(suggested.field)),
            None if mapper.lookup(path).is_some() => None,
            None => mapper.special(path).and_then(|_| listed(path)),
        },
    }
}

/// Whether a document of a split has a value for a field, or had one and is
/// deleted now.
fn is_filled(searcher: &Searcher, sign: &Sign) -> tantivy::Result<bool> {
    let field = match sign {
        Sign::Of(field) => *field,
        Sign::Listed(name) => {
            for segment in searcher.segment_readers() {
                if segment.inverted_index(name.field())?.get_term_info(name)?.is_some() {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
    };
    let entry = searcher.schema().get_field_entry(field);
    for segment in searcher.segment_readers() {
        if entry.is_indexed() {
            if segment.inverted_index(field)?.terms().num_terms() > 0 {
                return Ok(true);
            }
        } else if entry.is_fast() {
            for column in segment.fast_fields().dynamic_column_handles(entry.name())? {
                if column.open()?.num_values() > 0 {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// The same field in several indexes, of one type.
#[derive(Debug, Default)]
struct Merged {
    metadata: bool,
    passthrough: Option<bool>,
    indexes: Vec<String>,
    not_searchable: Vec<String>,
    not_aggregatable: Vec<String>,
    not_passthrough: Vec<String>,
    not_dimension: Vec<String>,
    metrics: BTreeSet<Option<String>>,
    meta: BTreeMap<String, BTreeSet<String>>,
}

impl Merged {
    fn add(&mut self, index: &str, found: Capability) {
        let named = || index.to_string();
        self.metadata |= found.metadata;
        self.indexes.push(named());
        if !found.searchable {
            self.not_searchable.push(named());
        }
        if !found.aggregatable {
            self.not_aggregatable.push(named());
        }
        if !found.dimension {
            self.not_dimension.push(named());
        }
        self.metrics.insert(found.metric);
        if let Some(passthrough) = found.passthrough {
            self.passthrough = Some(self.passthrough.unwrap_or(true) && passthrough);
            if !passthrough {
                self.not_passthrough.push(named());
            }
        }
        for (key, value) in found.meta {
            self.meta.entry(key).or_default().insert(value);
        }
    }

    fn render(&self, kind: &str, only_type: bool) -> Value {
        let mut out = json!({
            "type": kind,
            "metadata_field": self.metadata,
            // No field has values made by a model.
            "inference": false,
            "searchable": self.not_searchable.is_empty(),
            "aggregatable": self.not_aggregatable.is_empty(),
        });
        if let Some(passthrough) = self.passthrough {
            out["passthrough"] = json!(passthrough);
        }
        if !only_type {
            out["indices"] = json!(self.indexes);
        }
        // Which ones it is that cannot, if others can.
        for (name, indexes) in [
            ("non_searchable_indices", &self.not_searchable),
            ("non_aggregatable_indices", &self.not_aggregatable),
            ("non_passthrough_indices", &self.not_passthrough),
            ("non_dimension_indices", &self.not_dimension),
        ] {
            if !indexes.is_empty() && indexes.len() < self.indexes.len() {
                out[name] = json!(indexes);
            }
        }
        if self.not_dimension.is_empty() {
            out["time_series_dimension"] = json!(true);
        }
        match self.metrics.first() {
            _ if self.metrics.len() > 1 => out["metric_conflicts_indices"] = json!(self.indexes),
            Some(Some(metric)) => out["time_series_metric"] = json!(metric),
            _ => {}
        }
        if !self.meta.is_empty() {
            out["meta"] = json!(self.meta);
        }
        out
    }
}

/// What indexes have, by name of the field and by type.
fn merge(indexes: BTreeMap<String, Fields>, unmapped: bool) -> Value {
    let names: Vec<String> = indexes.keys().cloned().collect();
    let mut merged: BTreeMap<String, BTreeMap<&'static str, Merged>> = BTreeMap::new();
    for (index, fields) in indexes {
        for (path, found) in fields {
            merged.entry(path).or_default().entry(found.kind).or_default().add(&index, found);
        }
    }
    let mut out = Map::new();
    for (path, mut types) in merged {
        if unmapped {
            let mapped: HashSet<&String> = types.values().flat_map(|merged| &merged.indexes).collect();
            let missing: Vec<String> = names.iter().filter(|name| !mapped.contains(name)).cloned().collect();
            for index in missing {
                types.entry("unmapped").or_default().add(&index, Capability::default());
            }
        }
        let only_type = types.len() == 1;
        let types = types.iter().map(|(kind, merged)| (kind.to_string(), merged.render(kind, only_type)));
        out.insert(path, Value::Object(types.collect()));
    }
    json!({ "indices": names, "fields": out })
}

impl SearchService {
    /// Tells which fields indexes have, of what types, and what can be done
    /// with them: the answer of `_field_caps`.
    pub async fn field_capabilities(
        &self,
        scope: impl Into<Scope<'_>>,
        asked: &FieldsAsked,
    ) -> Result<Value> {
        let filters = Filters::parse(&asked.filters)?;
        let scope = scope.into();
        let mut parts = self.parts(scope).await?;
        if let Some(filter) = &asked.index_filter {
            let looked_up = self.body_looked_up(filter, scope.expand).await?;
            let filter = looked_up.as_ref().unwrap_or(filter);
            parts = self.possible(parts, filter, asked.runtime_mappings.as_ref()).await?;
        }
        let mut indexes = BTreeMap::new();
        for part in parts {
            let ctx = self.context_with(&part.manifest, asked.runtime_mappings.as_ref()).await?;
            let mapping = &part.manifest.config.mapping;
            let mut fields = fields_of(mapping, ctx.builder.mapper(), asked, &filters);
            if asked.only_filled {
                let filled = self.filled(&part, ctx.builder.mapper(), &fields).await?;
                fields.retain(|path, _| filled.contains(path));
            }
            if !filters.no_parents {
                add_parents(&mut fields, mapping, ctx.builder.mapper());
            }
            indexes.insert(part.manifest.config.name.clone(), fields);
        }
        Ok(merge(indexes, asked.unmapped))
    }

    /// Those of `fields` that documents have values for.
    async fn filled(&self, part: &Part, mapper: &Arc<DocMapper>, fields: &Fields) -> Result<HashSet<String>> {
        let manifest = &part.manifest;
        // With the path of the nested objects they are in.
        let mut wanted: Vec<(String, Option<Arc<str>>, Sign)> = Vec::new();
        let mut filled = HashSet::new();
        let has_documents = manifest.splits.iter().any(|split| split.num_docs > 0);
        for (path, found) in fields {
            let own = mapper.own_name(path);
            let level = mapper.level_around(own);
            match sign_of(own, level.map_or(mapper, |level| &level.mapper)) {
                Some(sign) => wanted.push((path.clone(), level.map(|level| level.path.clone()), sign)),
                None if path == DOC_COUNT => {}
                // Every document has these, and every index those.
                None if found.metadata
                    && !has_documents
                    && !matches!(path.as_str(), "_index" | MODE_FIELD) => {}
                // Not known, so it is not left out. Nor is a constant, even if
                // it waits for its value.
                None => {
                    filled.insert(path.clone());
                }
            }
        }
        // Most splits have values for most fields, so the largest settle
        // nearly all, and the others are asked for what is left.
        let mut splits = manifest.splits.clone();
        splits.sort_by_key(|split| std::cmp::Reverse(split.num_docs));
        let mut splits = splits.into_iter();
        let opened = AtomicUsize::new(0);
        let mut wave = 1;
        while !wanted.is_empty() {
            let batch: Vec<_> = splits.by_ref().take(wave).collect();
            if batch.is_empty() {
                break;
            }
            wave = (wave * 2).min(self.inner.config.split_concurrency.max(1));
            let asked = Arc::new(wanted.clone());
            let looks: Vec<_> = batch
                .iter()
                .map(|split| {
                    let (asked, opened) = (asked.clone(), &opened);
                    async move {
                        let index = manifest.config.name.as_str();
                        let split = self.reader(index, split, mapper, opened).await?;
                        let look = move || {
                            let levels = levels_of(&split.searcher).map_err(err)?;
                            let has = |(_, path, sign): &(String, Option<Arc<str>>, Sign)| {
                                let level = match (path, &levels) {
                                    (None, _) => return is_filled(&split.searcher, sign).map_err(err),
                                    (Some(path), Some(levels)) => levels.at(path)?,
                                    (Some(_), None) => None,
                                };
                                level.map_or(Ok(false), |level| {
                                    is_filled(level.stats.searcher(), sign).map_err(err)
                                })
                            };
                            asked.iter().map(has).collect::<Result<Vec<bool>>>()
                        };
                        tokio::task::spawn_blocking(look).await.map_err(join_err)?
                    }
                })
                .collect();
            let seen: Vec<Vec<bool>> =
                futures::stream::iter(looks).buffer_unordered(wave).try_collect().await?;
            let mut at = 0;
            wanted.retain(|(path, ..)| {
                let found = seen.iter().any(|seen| seen[at]);
                at += 1;
                if found {
                    filled.insert(path.clone());
                }
                !found
            });
        }
        Ok(filled)
    }
}

#[cfg(test)]
mod tests {
    use ruskdb_common::{CURRENT_FORMAT, IndexConfig};

    use super::*;

    fn config(name: &str, properties: Value) -> IndexConfig {
        let mapping = Mapping::from_request(&json!({ "properties": properties })).unwrap();
        IndexConfig { format: CURRENT_FORMAT, name: name.into(), mapping, ..IndexConfig::default() }
    }

    fn told(configs: &[IndexConfig], asked: &FieldsAsked) -> Value {
        let filters = Filters::parse(&asked.filters).unwrap();
        let of = |config: &IndexConfig| {
            let mapper = DocMapper::new(config).unwrap();
            let mut fields = fields_of(&config.mapping, &mapper, asked, &filters);
            if !filters.no_parents {
                add_parents(&mut fields, &config.mapping, &mapper);
            }
            (config.name.clone(), fields)
        };
        merge(configs.iter().map(of).collect(), asked.unmapped)["fields"].take()
    }

    fn asked(names: &[&str], filters: &[&str], types: &[&str]) -> FieldsAsked {
        let owned = |list: &[&str]| list.iter().map(|name| name.to_string()).collect();
        FieldsAsked {
            names: owned(names),
            filters: owned(filters),
            types: owned(types),
            ..Default::default()
        }
    }

    fn names(told: &Value) -> Vec<&str> {
        told.as_object().unwrap().keys().map(String::as_str).collect()
    }

    #[test]
    fn fields_bring_others_along() {
        let config = config(
            "i",
            json!({
                "a": { "type": "search_as_you_type", "max_shingle_size": 2, "meta": { "unit": "x" } },
                "b": { "type": "binary" }, "d": { "type": "binary", "doc_values": true },
                "f": { "type": "flattened" },
                "u": { "type": "text", "doc_values": true, "index": false },
            }),
        );
        let names = |filter: &str| FieldsAsked {
            names: vec!["*".into()],
            filters: vec!["-metadata".into(), filter.into()],
            ..FieldsAsked::default()
        };
        let all = told(std::slice::from_ref(&config), &names("-nested"));
        for (path, kind, searchable, aggregatable) in [
            ("a", "search_as_you_type", true, false),
            ("a._2gram", "search_as_you_type", true, false),
            ("a._index_prefix", "prefix", true, false),
            ("b", "binary", false, false),
            ("d", "binary", true, false),
            ("f", "flattened", true, true),
            ("u", "text", true, true),
        ] {
            let found = &all[path][kind];
            assert_eq!(found["searchable"], searchable, "{path}");
            assert_eq!(found["aggregatable"], aggregatable, "{path}");
            assert_eq!(found.get("meta").is_some(), path == "a", "{path}");
        }
        assert_eq!(all["f"]["flattened"]["passthrough"], false);
        assert_eq!(all.as_object().unwrap().len(), 7);
        assert_eq!(told(&[config], &names("-multifield")).as_object().unwrap().len(), 5);
    }

    #[test]
    fn fields_are_chosen_by_name_type_and_place() {
        let index = config(
            "a",
            json!({
                "title": { "type": "text", "fields": { "raw": { "type": "keyword" } } },
                "user": { "properties": { "name": { "type": "keyword" }, "age": { "type": "long" } } }
            }),
        );
        let index = [index];
        let fields = |names_asked: &[&str], filters: &[&str], types: &[&str]| {
            let told = told(&index, &asked(names_asked, filters, types));
            names(&told).into_iter().map(str::to_string).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(fields(&["title", "none"], &[], &[]), "title");
        assert_eq!(fields(&["user.age"], &[], &[]), "user user.age");
        assert_eq!(fields(&["*"], &["-metadata"], &[]), "title title.raw user user.age user.name");
        assert_eq!(fields(&["*"], &["-metadata", "-parent", "-multifield"], &[]), "title user.age user.name");
        assert_eq!(fields(&["*"], &[], &["long"]), "user user.age");
        assert!(fields(&["*"], &["+metadata"], &[]).starts_with("_doc_count _id _ignored _index"));
        assert_eq!(fields(&["*"], &["+metadata", "-metadata"], &[]), "");
        assert!(Filters::parse(&["metadata".into()]).is_err());
    }

    #[test]
    fn fields_of_nested_objects_are_told_like_others() {
        let inner = json!({
            "t": { "type": "text" }, "l": { "type": "long", "index": false },
            "s": { "type": "search_as_you_type", "max_shingle_size": 2 },
        });
        let index =
            [config("a", json!({ "o": { "type": "nested", "properties": inner }, "n": { "type": "long" } }))];
        let all = told(&index, &asked(&["*"], &["-metadata"], &[]));
        assert_eq!(names(&all), ["n", "o", "o.l", "o.s", "o.s._2gram", "o.s._index_prefix", "o.t"]);
        assert_eq!(all["o.t"]["text"]["aggregatable"], false);
        assert_eq!(all["o.l"]["long"]["searchable"], true);
        assert_eq!(names(&told(&index, &asked(&["*"], &["-metadata", "-nested"], &[]))), ["n"]);
    }

    #[test]
    fn dimensions_and_metrics_are_told() {
        let mut series = config(
            "a",
            json!({
                "d": { "type": "keyword", "time_series_dimension": true },
                "m": { "type": "long", "time_series_metric": "gauge" }
            }),
        );
        let plain = IndexConfig { name: "b".into(), ..series.clone() };
        series.settings.insert("mode".into(), "time_series".into());
        series.settings.insert("routing_path".into(), json!(["d"]));
        let asked = asked(&["*"], &[], &[]);
        let of_one = |index: &IndexConfig| told(std::slice::from_ref(index), &asked);
        let of_series = of_one(&series);
        assert_eq!(of_series["d"]["keyword"]["time_series_dimension"], true);
        assert_eq!(of_series["m"]["long"]["time_series_metric"], "gauge");
        let tsid = &of_series["_tsid"]["_tsid"];
        assert_eq!((&tsid["searchable"], &tsid["aggregatable"]), (&json!(false), &json!(true)));
        let of_plain = of_one(&plain).to_string();
        assert!(!of_plain.contains("time_series") && !of_plain.contains("_ts"), "{of_plain}");
        let both = told(&[series, plain], &asked);
        assert_eq!(both["d"]["keyword"]["non_dimension_indices"], json!(["b"]));
        assert_eq!(both["m"]["long"]["metric_conflicts_indices"], json!(["a", "b"]));
        assert_eq!(both["m"]["long"].get("time_series_metric"), None);
    }

    #[test]
    fn indexes_that_differ_are_named() {
        let indexes = [
            config(
                "a",
                json!({ "n": { "type": "long", "meta": { "unit": "ms" } }, "k": { "type": "keyword" } }),
            ),
            config("b", json!({ "n": { "type": "long", "meta": { "unit": "s" } }, "k": { "type": "long" } })),
            config("c", json!({ "n": { "type": "long", "index": false, "doc_values": false } })),
        ];
        let mut wanted = asked(&["n", "k"], &[], &[]);
        let told_plainly = told(&indexes, &wanted);
        let n = &told_plainly["n"]["long"];
        assert_eq!((&n["searchable"], &n["non_searchable_indices"]), (&json!(false), &json!(["c"])));
        assert_eq!((&n["aggregatable"], &n["non_aggregatable_indices"]), (&json!(false), &json!(["c"])));
        assert_eq!((&n["meta"], n.get("indices")), (&json!({ "unit": ["ms", "s"] }), None));
        let k = &told_plainly["k"];
        assert_eq!((&k["keyword"]["indices"], &k["long"]["indices"]), (&json!(["a"]), &json!(["b"])));
        assert_eq!(k.get("unmapped"), None);
        wanted.unmapped = true;
        let told = told(&indexes, &wanted);
        assert_eq!(told["k"]["unmapped"]["indices"], json!(["c"]));
        assert_eq!(told["n"].get("unmapped"), None);
    }
}
