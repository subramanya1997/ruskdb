//! Indexes in `time_series` mode: what their documents are known by.
//!
//! The dimensions of a document say which series it belongs to, its `_tsid`,
//! and with its time and the hash of its routing fields they make its `_id`.
//! Clients keep ids and compare them between clusters, so all three have the
//! form that Elasticsearch gives them.

use std::borrow::Cow;
use std::collections::BTreeMap;

use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use ruskdb_common::{
    Error, FieldMapping, IndexConfig, IndexMode, KeptSource, Kind, Leaf, Mapping, Problem, Result, TIMESTAMP,
    glob, java_text, mapping_error, murmur3,
};
use ruskdb_dates::DateFormat;
use serde_json::{Map, Value};
use tantivy::schema::Field;

use crate::left_out::{LEAVES_OUT, returns_as_written};
use crate::mapper::{DocMapper, MappedField};
use crate::values::{DATE_FORMAT, Scalar, ip_text};
use crate::written::Written;

/// The column that says which series a document belongs to.
pub const SERIES_FIELD: &str = "_tsid";

/// The column with the hash of the fields that `index.routing_path` names.
pub const ROUTING_HASH_FIELD: &str = "_ts_routing_hash";

/// Dimensions whose values have a hash of their own in the name of a series.
const MOST_HASHES: usize = 512;

/// Fields that may be dimensions, unless an index says otherwise.
const MOST_DIMENSIONS: u64 = 32_768;

const NANOS_PER_MILLI: i128 = 1_000_000;

/// The times that the documents of an index may be from, in nanoseconds: the
/// first, and the one that is too late.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Period {
    pub from: i128,
    pub until: i128,
}

impl Period {
    /// `None` for an index that is not in `time_series` mode.
    pub fn of(config: &IndexConfig) -> Result<Option<Self>> {
        if config.mode() != IndexMode::TimeSeries {
            return Ok(None);
        }
        let from = time(config, "time_series.start_time", "-9999-01-01T00:00:00Z")?;
        let until = time(config, "time_series.end_time", "9999-12-31T23:59:59.999Z")?;
        Ok(Some(Self { from, until }))
    }

    pub fn contains(&self, time: i128) -> bool {
        (self.from..self.until).contains(&time)
    }
}

/// What the settings of an index say about its series.
#[derive(Debug, Clone, PartialEq)]
struct Settings {
    routing_path: Vec<String>,
    period: Period,
    long_ids: bool,
}

/// A setting that is a list, or a text with commas in it.
fn list(config: &IndexConfig, name: &str) -> Vec<String> {
    match config.settings.get(name) {
        Some(Value::Array(items)) => items.iter().map(java_text).collect(),
        Some(Value::String(text)) => {
            text.split(',').map(|item| item.trim().to_owned()).filter(|item| !item.is_empty()).collect()
        }
        _ => Vec::new(),
    }
}

/// One of the times between which documents may be.
fn time(config: &IndexConfig, name: &str, usual: &str) -> Result<i128> {
    let given = config.settings.get(name).map(java_text);
    let text = given.as_deref().unwrap_or(usual);
    if text.is_empty() {
        return Err(Error::invalid("cannot parse empty datetime"));
    }
    let format = DateFormat::parse_pattern(DATE_FORMAT).map_err(|why| Error::invalid(why.to_string()))?;
    format.parse(text, None).map_err(|why| Error::invalid(why.to_string()))
}

impl Settings {
    /// `None` for an index in another mode.
    fn of(config: &IndexConfig) -> Result<Option<Self>> {
        let Some(period) = Period::of(config)? else { return Ok(None) };
        let routing_path = list(config, "routing_path");
        Ok(Some(Self { routing_path, period, long_ids: config.has_long_ids() }))
    }

    /// Refuses settings that do not go together.
    fn check(config: &IndexConfig) -> Result<Option<Self>> {
        let Some(settings) = Self::of(config)? else {
            if !list(config, "routing_path").is_empty() {
                return Err(Error::invalid("[index.routing_path] requires [index.mode=time_series]"));
            }
            if config.is_set("mapping.synthetic_id") {
                return Err(Error::invalid(format!(
                    "The setting [index.mapping.synthetic_id] is only permitted when [index.mode] is set to \
                     [TIME_SERIES]. Current mode: [{}].",
                    config.mode().name().to_uppercase()
                )));
            }
            return check_shards(config).map(|()| None);
        };
        let sorts = |name: &&String| name.starts_with("sort.") || *name == "routing_partition_size";
        if let Some(name) = config.settings.keys().find(sorts) {
            return Err(Error::invalid(format!(
                "[index.mode=time_series] is incompatible with [index.{name}]"
            )));
        }
        if settings.routing_path.is_empty() {
            let reason = "[index.mode=time_series] requires a non-empty [index.routing_path]";
            return Err(Error::invalid(reason));
        }
        if settings.period.until < settings.period.from {
            let reason = "index.time_series.end_time must be larger than index.time_series.start_time";
            return Err(Error::invalid(reason));
        }
        Ok(Some(settings))
    }
}

/// Refuses more than one shard for an index that others are joined with.
pub fn check_shards(config: &IndexConfig) -> Result<()> {
    let shards = config.number("number_of_shards").unwrap_or(1);
    if config.mode() == IndexMode::Lookup && shards != 1 {
        return Err(Error::invalid(format!(
            "index with [lookup] mode must have [index.number_of_shards] set to 1 or unset; provided {shards}"
        )));
    }
    Ok(())
}

/// Refuses to change until when the documents of an index may be to an earlier
/// time: there may be later ones already.
pub fn check_times(before: &IndexConfig, now: &IndexConfig) -> Result<()> {
    let name = "time_series.end_time";
    let (Some(known), Some(given)) = (before.settings.get(name), now.settings.get(name)) else {
        return Ok(());
    };
    if known == given || now.mode() != IndexMode::TimeSeries {
        return Ok(());
    }
    let until = time(before, name, "")?;
    if time(now, name, "")? >= until {
        return Ok(());
    }
    let (millis, given) = (until / 1_000_000, java_text(given));
    let reason = format!("index.{name} must be larger than current value [{millis}] but was [{given}]");
    Err(Error::invalid(reason))
}

/// Adds to a new index what its mode wants to be there.
pub fn complete(config: &mut IndexConfig) {
    let mode = config.mode();
    config.mapping.settle_elements(mode.element());
    if mode == IndexMode::VectorDb {
        config.settings.entry(LEAVES_OUT.to_owned()).or_insert_with(|| "true".into());
        // Its source is stored whatever is asked for, and the settings say so.
        if KeptSource::of(config) == KeptSource::Synthetic {
            config.settings.insert("mapping.source.mode".to_owned(), "STORED".into());
        }
    }
    if mode.has_times() {
        let wanted = || Value::Object(Map::from_iter([("enabled".to_owned(), Value::Bool(true))]));
        config.mapping.options.entry("_data_stream_timestamp".to_owned()).or_insert_with(wanted);
        if config.mapping.get(TIMESTAMP).is_none() {
            config.mapping.properties.insert(TIMESTAMP.to_owned(), FieldMapping::new(Kind::Date));
        }
    }
    config.settle_time();
}

/// Has an index that does not say which fields it routes by do so by all the
/// dimensions its mapping has or can come to have.
pub fn route_by_dimensions(config: &mut IndexConfig) {
    if config.mode() != IndexMode::TimeSeries || !list(config, "routing_path").is_empty() {
        return;
    }
    let mut paths = Vec::new();
    for leaf in config.mapping.leaves() {
        if is_dimension(leaf.field) {
            paths.push(leaf.path.clone());
        }
        paths.extend(dimension_keys(leaf.field).map(|key| format!("{}.{key}", leaf.path)));
    }
    open_paths(&config.mapping.properties, "", &mut paths);
    let templates = config.mapping.options.get("dynamic_templates").and_then(Value::as_array);
    for template in templates.into_iter().flatten().filter_map(Value::as_object).flat_map(Map::values) {
        let is_dimension = template.pointer("/mapping/time_series_dimension");
        if is_dimension.is_some_and(|yes| java_text(yes) == "true") {
            match template.get("path_match") {
                Some(Value::Array(patterns)) => paths.extend(patterns.iter().map(java_text)),
                Some(pattern) => paths.push(java_text(pattern)),
                None => {}
            }
        }
    }
    if !paths.is_empty() {
        config.settings.insert("routing_path".into(), paths.into());
    }
}

/// Patterns for the objects whose fields are all to be dimensions.
fn open_paths(fields: &BTreeMap<String, FieldMapping>, path: &str, out: &mut Vec<String>) {
    for (name, field) in fields {
        let path = if path.is_empty() { name.clone() } else { format!("{path}.{name}") };
        open_paths(&field.properties, &path, out);
        if field.has_dimensions() {
            out.retain(|known| !glob(&format!("{path}.*"), known));
            out.push(format!("{path}.*"));
        }
    }
}

/// Refuses settings and mappings of a new index, or of one that is about to
/// change, that its mode does not go with.
pub(crate) fn check(config: &IndexConfig) -> Result<()> {
    let settings = Settings::check(config)?;
    let leaves = config.mapping.leaves();
    let most = config.number("mapping.dimension_fields.limit").unwrap_or(MOST_DIMENSIONS);
    if leaves.iter().filter(|leaf| is_dimension(leaf.field)).count() as u64 > most {
        return Err(Error::invalid(format!("Limit of total dimension fields [{most}] has been exceeded")));
    }
    let nested = config.mapping.nested();
    let is_inside = |path: &str| {
        nested.iter().any(|nested| path.strip_prefix(&*nested.path).is_some_and(|rest| rest.starts_with('.')))
    };
    if let Some(leaf) = leaves.iter().find(|leaf| is_dimension(leaf.field) && is_inside(&leaf.path)) {
        let reason = format!("time_series_dimension can't be configured in nested field [{}]", leaf.path);
        return Err(Error::invalid(reason));
    }
    let Mapping { options, .. } = &config.mapping;
    let says = |name: &str, option: &str| options.get(name).and_then(|options| options.get(option));
    if config.mode() == IndexMode::VectorDb && returns_as_written(config) {
        return Err(Error::invalid(format!(
            "[index.{LEAVES_OUT}] cannot be set to [false] when [index.mode=vectordb_document]"
        )));
    }
    if config.mode().has_times() {
        let mode = config.settings.get("mapping.source.mode").map(|mode| java_text(mode).to_lowercase());
        if mode.as_deref() == Some("disabled") || says("_source", "enabled") == Some(&Value::Bool(false)) {
            let name = config.mode().name();
            let reason = format!("_source can not be disabled in index using [{name}] index mode");
            return Err(mapping_error(format!("Failed to parse mapping: {reason}")));
        }
        let is_partial = says("_source", "includes").or(says("_source", "excludes")).is_some();
        if is_partial && mode.as_deref() != Some("stored") {
            let reason = "filtering the stored _source is incompatible with synthetic source";
            return Err(mapping_error(format!("Failed to parse mapping: {reason}")));
        }
    }
    let Some(Settings { routing_path, .. }) = settings else { return Ok(()) };
    if says("_data_stream_timestamp", "enabled").is_some_and(|enabled| java_text(enabled) == "false") {
        let reason = "[_data_stream_timestamp] meta field has been disabled";
        return Err(Problem::new(500, "illegal_state_exception", reason).into());
    }
    if says("_routing", "required").is_some_and(|required| java_text(required) == "true") {
        return Err(Error::invalid(NO_ROUTING));
    }
    check_shadows(&config.mapping, &leaves)?;
    check_path(&config.mapping, &leaves, &routing_path)
}

/// Runtime fields must not hide what says which series a document belongs to.
fn check_shadows(mapping: &Mapping, leaves: &[Leaf<'_>]) -> Result<()> {
    for (name, _) in mapping.runtime() {
        for Leaf { path, field, .. } in leaves {
            let is_key = |key: &str| name.strip_prefix(path.as_str()) == Some(&format!(".{key}"));
            if path == name && (is_dimension(field) || dimension_keys(field).next().is_some())
                || dimension_keys(field).any(is_key)
            {
                return Err(shadowed(name, "dimension"));
            }
            if path == name && field.text("time_series_metric").is_some() {
                return Err(shadowed(name, "metric"));
            }
        }
        if [TIMESTAMP, SERIES_FIELD].contains(&name.as_str()) {
            return Err(mapping_error(format!(
                "runtime field [{name}] shadows an index sort field, which would prevent shards from being \
                 allocated"
            )));
        }
    }
    Ok(())
}

fn shadowed(name: &str, what: &str) -> Error {
    mapping_error(format!("Field [{name}] attempted to shadow a time_series_{what}"))
}

/// Why nobody can say how the documents of such an index are to be routed.
pub const NO_ROUTING: &str =
    "routing is forbidden on CRUD operations that target indices in [index.mode=time_series]";

fn is_dimension(field: &FieldMapping) -> bool {
    field.flag("time_series_dimension", false)
}

/// The keys of a flattened field that are dimensions.
pub(crate) fn dimension_keys(field: &FieldMapping) -> impl Iterator<Item = &str> {
    let keys = field.options.get("time_series_dimensions").and_then(Value::as_array);
    keys.into_iter().flatten().filter_map(Value::as_str)
}

/// All fields that a document's routing hash may be made of have to be
/// dimensions, or two documents of a series could be apart.
fn check_path(mapping: &Mapping, leaves: &[Leaf<'_>], routing_path: &[String]) -> Result<()> {
    fn objects(fields: &BTreeMap<String, FieldMapping>, path: &str, out: &mut Vec<String>) {
        for (name, field) in fields.iter().filter(|(_, field)| field.kind.is_object()) {
            let path = if path.is_empty() { name.clone() } else { format!("{path}.{name}") };
            objects(&field.properties, &path, out);
            out.push(path);
        }
    }
    let refuse = |what: String| {
        Err(Error::invalid(format!(
            "All fields that match routing_path must be configured with [time_series_dimension: true] or \
             flattened fields with a list of dimensions in [time_series_dimensions] and without the [script] \
             parameter. {what}"
        )))
    };
    let mut named = Vec::new();
    objects(&mapping.properties, "", &mut named);
    for pattern in routing_path {
        if let Some((name, field)) = mapping.runtime().find(|(name, _)| glob(pattern, name)) {
            let kind = field.get("type").and_then(Value::as_str).unwrap_or_default();
            return refuse(format!("[{name}] was a runtime [{kind}]."));
        }
        if let Some(object) = named.iter().find(|name| *name == pattern) {
            return Err(Error::invalid(format!(
                "All fields that match routing_path must be flattened fields. [{object}] was [object]."
            )));
        }
        for leaf in leaves {
            let found = match leaf.field.kind {
                Kind::Flattened => {
                    let below =
                        pattern.strip_prefix(leaf.path.as_str()).is_some_and(|rest| rest.starts_with('.'));
                    glob(pattern, &leaf.path) || below
                }
                _ => glob(pattern, &leaf.path),
            };
            let fits = is_dimension(leaf.field) || dimension_keys(leaf.field).next().is_some();
            if found && !fits {
                return refuse(format!("[{}] was not a dimension.", leaf.path));
            }
            if found && leaf.field.options.contains_key("script") {
                return refuse(format!("[{}] has a [script] parameter.", leaf.path));
            }
        }
    }
    Ok(())
}

/// The dimensions of a document, by the names of their fields.
#[derive(Default)]
pub(crate) struct Dimensions<'a>(Vec<(Cow<'a, str>, Vec<u8>)>);

impl<'a> Dimensions<'a> {
    pub fn add_word(&mut self, name: Cow<'a, str>, word: &str) {
        let mut bytes = Vec::with_capacity(word.len() + 3);
        bytes.push(b's');
        add_length(&mut bytes, word.len());
        bytes.extend(word.as_bytes());
        self.0.push((name, bytes));
    }

    /// Of numbers only the whole part counts.
    pub fn add(&mut self, name: Cow<'a, str>, value: &Scalar) {
        let whole = |number: i64| [&b"l"[..], &number.to_be_bytes()].concat();
        let bytes = match value {
            Scalar::Long(number) => whole(*number),
            Scalar::Double(number) => whole(*number as i64),
            Scalar::UnsignedLong(number) => match i64::try_from(*number) {
                Ok(number) => whole(number),
                Err(_) => [&b"u"[..], &(number ^ 1 << 63).to_be_bytes()].concat(),
            },
            Scalar::Boolean(yes) => if *yes { b"bt" } else { b"bf" }.to_vec(),
            Scalar::Ip(ip) => return self.add_word(name, &ip_text(*ip)),
            Scalar::Text(text) => return self.add_word(name, text),
            // No other can be a dimension.
            Scalar::Date(_)
            | Scalar::Binary(_)
            | Scalar::Range(_)
            | Scalar::Point(_)
            | Scalar::Place(_)
            | Scalar::Shape(_) => return,
        };
        self.0.push((name, bytes));
    }

    /// A hash of the names, one for each of the first values, and one of all
    /// values. Series of the same kind are next to each other that way, and
    /// with them those that agree in the first dimensions.
    fn series(mut self) -> Vec<u8> {
        self.0.sort_by(|(a, _), (b, _)| a.cmp(b));
        let (mut names, mut firsts, mut values) = (Vec::new(), Vec::new(), Vec::new());
        let mut last: Option<&str> = None;
        for (name, value) in &self.0 {
            if last != Some(name) {
                // Room for every character at its longest.
                let end = names.len() + 3 * name.encode_utf16().count();
                names.extend(name.as_bytes());
                names.resize(end, 0);
                if firsts.len() < 4 * MOST_HASHES {
                    firsts.extend(murmur3::hash32(value).to_le_bytes());
                }
                last = Some(name);
            }
            let end = values.len() + room(value.len());
            values.extend(value);
            values.resize(end, 0);
        }
        let mut out = Vec::with_capacity(firsts.len() + 34);
        add_length(&mut out, firsts.len() + 32);
        out.extend(hash128(&names));
        out.extend(firsts);
        out.extend(hash128(&values));
        out
    }
}

/// How many bytes a value takes up among the others.
fn room(length: usize) -> usize {
    match length {
        0..=8 => 8,
        _ => (length + (length / 8).max(3)).next_multiple_of(8),
    }
}

/// Seven bits at a time, the lowest first.
fn add_length(out: &mut Vec<u8>, mut length: usize) {
    while length > 0x7f {
        out.push(length as u8 | 0x80);
        length >>= 7;
    }
    out.push(length as u8);
}

fn hash128(bytes: &[u8]) -> [u8; 16] {
    let (low, high) = murmur3::hash128(bytes);
    let mut out = [0; 16];
    out[..8].copy_from_slice(&low.to_le_bytes());
    out[8..].copy_from_slice(&high.to_le_bytes());
    out
}

fn text(bytes: &[u8]) -> String {
    BASE64_URL_SAFE_NO_PAD.encode(bytes)
}

/// What a document is known by.
#[derive(Debug, Clone, PartialEq)]
pub struct Identity {
    pub id: String,
    pub(crate) series: String,
    pub(crate) routing_hash: String,
    nanos: i128,
}

impl Identity {
    /// What it is a measurement of, and when that was taken.
    pub fn name(&self) -> String {
        format!("{}@{}", self.series, instant(self.nanos, 3))
    }
}

/// How the documents of an index in `time_series` mode are told apart.
pub struct Series {
    index: String,
    settings: Settings,
    /// See [`SERIES_FIELD`] and [`ROUTING_HASH_FIELD`].
    pub(crate) series: MappedField,
    pub(crate) routing_hash: MappedField,
}

impl Series {
    /// `None` for an index in another mode. `declare` adds a column for
    /// words.
    pub(crate) fn new(config: &IndexConfig, mut declare: impl FnMut(&str) -> Field) -> Result<Option<Self>> {
        let Some(settings) = Settings::of(config)? else { return Ok(None) };
        let mut column = |name: &str| MappedField::of_words(config, name, declare(name));
        let (series, routing_hash) = (column(SERIES_FIELD)?, column(ROUTING_HASH_FIELD)?);
        Ok(Some(Self { index: config.name.clone(), settings, series, routing_hash }))
    }

    /// The hash of the values of the fields that the index routes by, as they
    /// are written in the document.
    pub(crate) fn hash(&self, raw: &str, document: &Value) -> Result<u32> {
        let written = Written::new(raw, document);
        let mut found = Found { path: &self.settings.routing_path, written, pairs: Vec::new() };
        found.look(&mut String::new(), document, false).map_err(|what| unroutable(&what))?;
        let mut pairs = found.pairs;
        if pairs.is_empty() {
            return Err(unroutable("source didn't contain any routing fields"));
        }
        pairs.sort_by(|(a, _), (b, _)| a.cmp(b));
        Ok(pairs.iter().fold(0u32, |hash, (_, pair)| hash.wrapping_mul(31).wrapping_add(*pair)))
    }

    /// Refuses a field the mapping is not to have if the index routes by it.
    pub(crate) fn check_left_out(&self, parent: &str, key: &str, value: &Value) -> Result<()> {
        let name = if parent.is_empty() { key.to_owned() } else { format!("{parent}.{key}") };
        let paths = &self.settings.routing_path;
        let is_routed = match value {
            Value::Null => false,
            Value::Object(object) if object.is_empty() => false,
            _ => paths.iter().any(|path| glob(path, &name) || path.starts_with(&format!("{name}."))),
        };
        if !is_routed {
            return Ok(());
        }
        let reason = format!(
            "All fields matching [routing_path] must be mapped but [{name}] was declared as [dynamic: false]"
        );
        Err(Problem::bad("document_parsing_exception", reason).into())
    }

    /// Refuses a time, in nanoseconds, that is not one of the index.
    pub(crate) fn check_time(&self, nanos: i128) -> Result<(), String> {
        let refuse = |than: &str, bound: i128| {
            let (value, bound) = (instant(nanos, 0), instant(bound, 0));
            Err(format!("time series index {TIMESTAMP} value [{value}] must be {than} than {bound}"))
        };
        let period = &self.settings.period;
        match nanos {
            nanos if nanos < period.from => refuse("larger", period.from),
            nanos if nanos >= period.until => refuse("smaller", period.until),
            _ => Ok(()),
        }
    }

    /// What the document with these dimensions is known by. `kind` is that of
    /// the time, given in nanoseconds.
    pub(crate) fn identify(
        &self,
        hash: u32,
        dimensions: Dimensions<'_>,
        nanos: i128,
        kind: Kind,
    ) -> Identity {
        let time = if kind == Kind::DateNanos { nanos } else { nanos.div_euclid(NANOS_PER_MILLI) };
        // Milliseconds of the years that the index takes fit, and so does what
        // a column of nanoseconds took.
        let time = time as i64;
        let series = dimensions.series();
        let id = match self.settings.long_ids {
            // The newest document of a series comes first.
            true => [&series[..], &i64::MAX.wrapping_sub(time).to_be_bytes(), &hash.to_be_bytes()].concat(),
            false => {
                let (low, _) = murmur3::hash128(&series);
                [&hash.to_le_bytes()[..], &low.to_le_bytes(), &time.to_be_bytes()].concat()
            }
        };
        Identity { id: text(&id), series: text(&series), routing_hash: text(&hash.to_le_bytes()), nanos }
    }

    /// Refuses the id a document came with if that is not its own.
    pub(crate) fn check_id(&self, given: &str, own: &str) -> Result<(), String> {
        if given == own {
            return Ok(());
        }
        let index = &self.index;
        Err(format!(
            "_id must be unset or set to [{own}] but was [{given}] because [{index}] is in time_series mode"
        ))
    }
}

fn unroutable(why: &str) -> Error {
    Error::invalid(format!("Error extracting routing: {why}"))
}

/// A time the way it is written in errors and settings, with `least` digits of a second
/// and no more than it needs.
pub fn instant(nanos: i128, least: usize) -> String {
    let fraction = nanos.rem_euclid(1_000_000_000);
    let pattern = match fraction {
        0 if least == 0 => "uuuu-MM-dd'T'HH:mm:ssXX",
        _ if fraction % 1_000_000 == 0 => "uuuu-MM-dd'T'HH:mm:ss.SSSXX",
        _ if fraction % 1_000 == 0 => "uuuu-MM-dd'T'HH:mm:ss.SSSSSSXX",
        _ => "uuuu-MM-dd'T'HH:mm:ss.SSSSSSSSSXX",
    };
    let written = DateFormat::parse_pattern(pattern).ok().and_then(|format| format.format(nanos, None).ok());
    written.unwrap_or_else(|| nanos.to_string())
}

/// The values a document has for the fields it is routed by.
struct Found<'a> {
    path: &'a [String],
    written: Written<'a>,
    /// By the name of the field, the hash of that and the value.
    pairs: Vec<(String, u32)>,
}

impl Found<'_> {
    /// Whether `path` itself is meant.
    fn is_meant(&self, path: &str) -> bool {
        self.path.iter().any(|pattern| glob(pattern, path))
    }

    /// Whether something within the object at `path` may be meant.
    fn may_have(&self, path: &str) -> bool {
        let within = format!("{path}.");
        self.path.iter().any(|pattern| match pattern.split_once('*') {
            Some((start, _)) => start.starts_with(&within) || within.starts_with(start),
            None => pattern.starts_with(&within),
        })
    }

    /// Looks through what a document has at `path`. All of it counts if
    /// `inside` something that is meant.
    fn look(&mut self, path: &mut String, value: &Value, inside: bool) -> Result<(), String> {
        let refuse =
            |token| Err(format!("Failed to parse object: expecting value token but found [{token}]"));
        match value {
            Value::Object(object) => {
                for (key, value) in object {
                    let outer = path.len();
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(key);
                    let inside = inside || self.is_meant(path);
                    if inside || matches!(value, Value::Object(_) | Value::Array(_)) && self.may_have(path) {
                        self.look(path, value, inside)?;
                    }
                    path.truncate(outer);
                }
                Ok(())
            }
            Value::Array(items) => {
                for item in items {
                    let before = self.pairs.len();
                    match item {
                        Value::Object(_) => {
                            self.look(path, item, inside)?;
                            if inside || self.pairs.len() > before {
                                return refuse("START_OBJECT");
                            }
                        }
                        Value::Array(_) if inside => return refuse("START_ARRAY"),
                        Value::Null if inside => return refuse("VALUE_NULL"),
                        _ if inside => self.look(path, item, inside)?,
                        _ => {}
                    }
                }
                Ok(())
            }
            Value::Null => Ok(()),
            _ => {
                if let (true, Some(word)) = (inside, self.written.word(value, true)) {
                    let pair = murmur3::hash32(path.as_bytes()) ^ murmur3::hash32(word.as_bytes());
                    self.pairs.push((path.clone(), pair));
                }
                Ok(())
            }
        }
    }
}

impl DocMapper {
    /// How documents are told apart, for an index in `time_series` mode.
    pub fn series(&self) -> Option<&Series> {
        self.series.as_deref()
    }

    /// Refuses a runtime field of a request that would hide what tells series
    /// apart.
    pub(crate) fn check_shadow(&self, name: &str) -> Result<()> {
        let Some(series) = &self.series else { return Ok(()) };
        if series.settings.routing_path.iter().any(|path| glob(path, name)) {
            let reason = format!("runtime fields may not match [routing_path] but [{name}] matched");
            return Err(Error::invalid(reason));
        }
        let field = self.fields.iter().find(|field| field.name == name);
        if field.is_some_and(|field| field.dimension || !field.dimension_keys.is_empty())
            || self.dimensions().any(|dimension| dimension == name)
        {
            return Err(shadowed(name, "dimension"));
        }
        match field.is_some_and(|field| field.metric.is_some()) {
            true => Err(shadowed(name, "metric")),
            false => Ok(()),
        }
    }

    /// The fields and keys that tell series apart, in an index in that mode.
    pub fn dimensions(&self) -> impl Iterator<Item = String> {
        let fields = self.series.iter().flat_map(|_| self.all());
        fields.flat_map(|field| {
            let own = field.dimension.then(|| field.name.clone());
            own.into_iter().chain(field.dimension_keys.iter().map(|key| format!("{}.{key}", field.name)))
        })
    }

    /// The column that is there for the series, if `name` is that of one.
    /// These have values for all documents, and cannot be searched.
    pub fn series_column(&self, name: &str) -> Option<&MappedField> {
        let series = self.series.as_ref()?;
        [&series.series, &series.routing_hash].into_iter().find(|column| column.name == name)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::document::Built;

    fn config(settings: Value, properties: Value) -> IndexConfig {
        let mapping = Mapping::from_request(&json!({ "properties": properties })).unwrap();
        let mut config = IndexConfig { name: "k8s".into(), mapping, format: 3, ..IndexConfig::default() };
        config.settings = settings.as_object().unwrap().clone();
        config.settings.insert("mode".into(), "time_series".into());
        complete(&mut config);
        config.settle();
        config
    }

    fn mapper(settings: Value, properties: Value) -> DocMapper {
        let config = config(settings, properties);
        DocMapper::check(&config).unwrap();
        DocMapper::new(&config).unwrap()
    }

    fn build(mapper: &DocMapper, id: &str, raw: &str) -> Result<Built> {
        mapper.build(id, raw, &serde_json::from_str(raw).unwrap())
    }

    fn identity(mapper: &DocMapper, raw: &str) -> Identity {
        build(mapper, "", raw).unwrap().identity.unwrap()
    }

    fn dimension(kind: &str) -> Value {
        json!({ "type": kind, "time_series_dimension": true })
    }

    /// All ids here are those Elasticsearch gives the same documents.
    #[test]
    fn documents_have_the_ids_of_elasticsearch() {
        let pod = json!({ "pod": { "properties": { "uid": dimension("keyword") } } });
        let mapper = mapper(
            json!({ "routing_path": ["metricset", "k8s.pod.uid"], "mapping.synthetic_id": false }),
            json!({ "metricset": dimension("keyword"), "k8s": { "properties": pod } }),
        );
        let raw = r#"{"@timestamp":"2021-04-28T18:50:03.142Z","metricset":"pod",
            "k8s":{"pod":{"uid":"df3145b3-0563-4d3b-a0f7-897eb2876ea9"}}}"#;
        let known = identity(&mapper, raw);
        assert_eq!(known.id, "cn4excfoxSs_KdA5AAABeRnRFAY");
        assert_eq!(known.series, "KCjEJ9R_BgO8TRX2QOd6dpQ5ihHD--qoyLTiOy0pmP6_RAIE-e0-dKQ");
        assert_eq!(known.routing_hash, "cn4exQ");
        assert!(known.name().ends_with("-dKQ@2021-04-28T18:50:03.142Z"));
        assert!(build(&mapper, &known.id, raw).is_ok());
        let why = build(&mapper, "abc", raw).err().unwrap().to_string();
        assert!(
            why.contains("_id must be unset or set to [cn4excfoxSs_KdA5AAABeRnRFAY] but was [abc]"),
            "{why}"
        );
    }

    #[test]
    fn longer_ids_say_what_a_document_measures() {
        let mapper = mapper(
            json!({ "routing_path": "a" }),
            json!({ "a": dimension("keyword"), "b": dimension("long"), "n": { "type": "long" } }),
        );
        let known = identity(&mapper, r#"{"@timestamp":"2021-04-28T18:50:04Z","a":"x","b":1,"n":1}"#);
        assert_eq!(known.id, "KN9Aju-LbkcmrbjFxLzSb25QElUhrZuNbxzcbaCScQqFNKFzD_EOx4p___6G5i7onwK_8qk");
        assert_eq!(known.series, "KN9Aju-LbkcmrbjFxLzSb25QElUhrZuNbxzcbaCScQqFNKFzD_EOx4o");
        assert_eq!(known.routing_hash, "qfK_Ag");
        let several = identity(&mapper, r#"{"@timestamp":"2021-04-28T18:50:04Z","a":["z","w"],"n":4}"#);
        assert_eq!(several.id, "JBZVSUHvORNzL-BJM_4MUmuN0O8Cr8C_oh4tTGY6uy6bsohgMn___obmLuifgBF1qA");
    }

    #[test]
    fn documents_have_to_be_of_the_index() {
        let settings = json!({ "routing_path": ["a", "o.*"], "time_series.start_time": "2021-04-28T00:00:00Z",
                               "time_series.end_time": "2021-04-29T00:00:00Z" });
        let keys = json!({ "type": "flattened", "time_series_dimensions": ["k", "l.m"] });
        let mapper =
            mapper(settings, json!({ "a": dimension("keyword"), "o": keys, "n": { "type": "long" } }));
        let refused = |raw: &str| build(&mapper, "", raw).err().map(|e| e.to_string()).unwrap_or_default();
        let at = |time: &str| refused(&format!(r#"{{"@timestamp":"{time}","a":"x"}}"#));
        assert_eq!(at("2021-04-28T00:00:00Z") + &at("2021-04-28T23:59:59.999Z"), "");
        for (time, why) in [
            ("2021-04-29T00:00:00Z", "[2021-04-29T00:00:00Z] must be smaller than 2021-04-29T00:00:00Z"),
            (
                "2021-04-27T23:59:59.999Z",
                "[2021-04-27T23:59:59.999Z] must be larger than 2021-04-28T00:00:00Z",
            ),
        ] {
            assert!(at(time).contains(why), "{}", at(time));
        }
        for (raw, why) in [
            (r#"{"a":"x"}"#, "[@timestamp] is missing"),
            (r#"{"@timestamp":"2021-04-28T00:00:00Z","n":1}"#, "didn't contain any routing fields"),
            (r#"{"@timestamp":"2021-04-28T00:00:00Z","a":null}"#, "didn't contain any routing fields"),
            (r#"{"@timestamp":"2021-04-28T00:00:00Z","a":["x",null]}"#, "found [VALUE_NULL]"),
            (r#"{"@timestamp":"2021-04-28T00:00:00Z","a":["x",["y"]]}"#, "found [START_ARRAY]"),
            (
                r#"{"@timestamp":"2021-04-28T00:00:00Z","a":"x","n":"z"}"#,
                "in a time series document. Preview",
            ),
        ] {
            assert!(refused(raw).contains(why), "{raw}: {}", refused(raw));
        }
        // Keys that are no dimensions make no difference, others do.
        let of = |o: &str| identity(&mapper, &format!(r#"{{"@timestamp":"2021-04-28T01:00:00Z","o":{o}}}"#));
        assert_eq!(of(r#"{"k":"1","x":"1"}"#).series, of(r#"{"k":1,"x":"2"}"#).series);
        assert_ne!(of(r#"{"k":"1","l":{"m":"1"}}"#).series, of(r#"{"k":"1","l":{"m":"2"}}"#).series);
    }

    #[test]
    fn nested_objects_do_not_say_what_a_document_is() {
        let inner = json!({ "@timestamp": { "type": "date" }, "q": { "type": "long" } });
        let mapper = mapper(
            json!({ "routing_path": ["a"] }),
            json!({ "n": { "type": "nested", "properties": inner }, "a": dimension("keyword") }),
        );
        let of = |n: &str| format!(r#"{{"@timestamp":"2021-04-28T01:00:00Z","a":"x","n":{n}}}"#);
        let raw = of(r#"[{"@timestamp":"1999-01-01","q":1},{"@timestamp":"2099-01-01","q":2}]"#);
        let built = build(&mapper, "", &raw).unwrap();
        assert_eq!(built.objects[0].docs.len(), 2);
        assert_eq!(built.identity, Some(identity(&mapper, &of("null"))));
        assert_eq!(built.times, build(&mapper, "", &of("[]")).unwrap().times);
    }

    #[test]
    fn mappings_and_settings_have_to_fit() {
        let refused = |settings: Value, properties: Value| {
            DocMapper::check(&config(settings, properties)).err().map(|e| e.to_string()).unwrap_or_default()
        };
        let by_a = || json!({ "routing_path": ["a"] });
        assert_eq!(refused(by_a(), json!({ "a": dimension("ip") })), "");
        assert_eq!(refused(json!({ "routing_path": ["nowhere"] }), json!({})), "");
        for (settings, properties, why) in [
            (json!({}), json!({}), "requires a non-empty [index.routing_path]"),
            (
                json!({ "routing_path": "a", "sort.field": "a" }),
                json!({}),
                "incompatible with [index.sort.field]",
            ),
            (
                json!({ "routing_path": "a", "time_series.start_time": "2021-04-29T00:00:00Z",
                        "time_series.end_time": "2021-04-28T00:00:00Z" }),
                json!({}),
                "end_time must be larger than index.time_series.start_time",
            ),
            (by_a(), json!({ "a": { "type": "keyword" } }), "[a] was not a dimension."),
            (
                json!({ "routing_path": "a*" }),
                json!({ "ab": { "type": "date" } }),
                "[ab] was not a dimension.",
            ),
            (by_a(), json!({ "a": { "type": "flattened" } }), "[a] was not a dimension."),
            (by_a(), json!({ "a": { "properties": { "b": dimension("long") } } }), "[a] was [object]."),
            (
                json!({ "routing_path": "a", "mapping.dimension_fields.limit": 1 }),
                json!({ "a": dimension("long"), "b": dimension("long") }),
                "Limit of total dimension fields [1] has been exceeded",
            ),
            (
                by_a(),
                json!({ "a": dimension("ip"), "n": { "type": "nested", "properties": {
                    "o": { "properties": { "k": dimension("long") } },
                } } }),
                "can't be configured in nested field [n.o.k]",
            ),
        ] {
            let found = refused(settings, properties);
            assert!(found.contains(why), "{why}: {found}");
        }
    }

    #[test]
    fn only_time_series_have_columns_for_them() {
        let fields =
            json!({ "a": dimension("keyword"), "n": { "type": "long", "time_series_metric": "gauge" } });
        let mut config = config(json!({ "routing_path": "a" }), fields);
        let names = |config: &IndexConfig| -> Vec<String> {
            let mapper = DocMapper::new(config).unwrap();
            mapper.schema().fields().map(|(_, field)| field.name().to_owned()).collect()
        };
        assert_eq!(names(&config)[6..], [SERIES_FIELD, ROUTING_HASH_FIELD, "@timestamp", "a", "n"]);
        config.settings.clear();
        DocMapper::check(&config).unwrap();
        assert_eq!(names(&config)[6..], ["@timestamp", "a", "n"]);
        config.settings.insert("routing_path".into(), json!(["a"]));
        assert!(DocMapper::check(&config).is_err());
    }
}
