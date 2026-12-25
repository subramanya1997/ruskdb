//! A document with one value or more of every kind of field.

use std::borrow::Cow;
use std::path::PathBuf;

use base64::Engine;
use ruskdb_script::{Column, FieldKind, Host, Refusal, Values};
use serde_json::Value as Json;

/// The test data is in the repository, but another directory can be named to
/// try new recordings.
fn read(name: &str) -> String {
    let own = || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let dir = std::env::var_os("SCRIPT_CASES").map_or_else(own, PathBuf::from);
    std::fs::read_to_string(dir.join(name)).unwrap()
}

pub fn file(name: &str) -> Json {
    serde_json::from_str(&read(name)).unwrap()
}

pub fn lines(name: &str) -> Vec<Json> {
    read(name).lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

pub fn iso(millis: i64) -> Json {
    let at = jiff::Timestamp::from_millisecond(millis).unwrap();
    format!("{at:.3}").into()
}

pub struct Segment {
    source: String,
    columns: Vec<(String, FieldKind, Vec<Json>)>,
    /// Fields whose values cannot be read, and why.
    refused: Vec<(String, String)>,
}

impl Segment {
    pub fn new(mapping: &Json, document: &Json) -> Segment {
        let mut segment = Segment { source: document.to_string(), columns: Vec::new(), refused: Vec::new() };
        for (name, field) in mapping.as_object().unwrap() {
            let kind = field["type"].as_str().unwrap();
            let values = match &document[name] {
                Json::Null => Vec::new(),
                Json::Array(values) if kind != "dense_vector" => values.clone(),
                value => vec![value.clone()],
            };
            if kind == "text" {
                let why = format!(
                    "Fielddata is disabled on [{name}] in [sc-docs]. Text fields are not optimised for operations \
                     that require per-document field data like aggregations and sorting, so these operations are \
                     disabled by default. Please use a keyword field instead. Alternatively, set fielddata=true on \
                     [{name}] in order to load field data by uninverting the inverted index. Note that this can use \
                     significant memory."
                );
                segment.refused.push((name.clone(), why));
            } else if field["doc_values"] == false {
                let why = format!(
                    "Can't load fielddata on [{name}] because fielddata is unsupported on fields of type [{kind}]. \
                     Use doc values instead."
                );
                segment.refused.push((name.clone(), why));
            } else if kind == "flattened" {
                for (key, value) in document[name].as_object().into_iter().flatten() {
                    segment.columns.push((format!("{name}.{key}"), FieldKind::Keyword, vec![value.clone()]));
                }
            } else if let Some(kind) = kind_of(field) {
                segment.columns.push((name.clone(), kind, values));
            }
        }
        segment
    }
}

fn kind_of(field: &Json) -> Option<FieldKind> {
    Some(match field["type"].as_str()? {
        "long" => FieldKind::Long,
        "integer" => FieldKind::Integer,
        "short" => FieldKind::Short,
        "byte" => FieldKind::Byte,
        "unsigned_long" => FieldKind::UnsignedLong,
        "double" => FieldKind::Double,
        "float" => FieldKind::Float,
        "half_float" => FieldKind::HalfFloat,
        "scaled_float" => FieldKind::ScaledFloat,
        "boolean" => FieldKind::Boolean,
        "date" => FieldKind::Date,
        "date_nanos" => FieldKind::DateNanos,
        "keyword" | "wildcard" | "version" => FieldKind::Keyword,
        "ip" => FieldKind::Ip,
        "geo_point" => FieldKind::GeoPoint,
        "binary" => FieldKind::Binary,
        "dense_vector" if field["element_type"] == "byte" => FieldKind::ByteVector,
        "dense_vector" if field["element_type"] == "bit" => FieldKind::BitVector,
        "dense_vector" => FieldKind::DenseVector,
        _ => return None,
    })
}

/// Coordinates are kept in 32 bits each.
fn rounded(degrees: f64, span: f64) -> f64 {
    let step = span / 2f64.powi(32);
    (degrees / step).floor() * step
}

impl Host for Segment {
    fn column(&self, field: &str) -> Result<Option<Column>, String> {
        if let Some((_, why)) = self.refused.iter().find(|(name, _)| name == field) {
            return Err(why.clone());
        }
        let place = self.columns.iter().position(|(name, ..)| name == field);
        Ok(place.map(|id| Column { id, kind: self.columns[id].1 }))
    }

    fn read(&self, column: usize, _doc: u32, out: &mut Values) -> Result<(), Refusal> {
        let (_, kind, values) = &self.columns[column];
        let date = |value: &Json| {
            let text = value.as_str().unwrap();
            let text = if text.contains('T') { text.to_string() } else { format!("{text}T00:00:00Z") };
            text.parse::<jiff::Timestamp>().unwrap()
        };
        let mut longs = Vec::new();
        let mut texts = Vec::new();
        for value in values {
            match kind {
                FieldKind::UnsignedLong => longs.push(value.as_u64().unwrap() as i64),
                FieldKind::Boolean => longs.push(value.as_bool().unwrap() as i64),
                FieldKind::Date => longs.push(date(value).as_millisecond()),
                FieldKind::DateNanos => longs.push(date(value).as_nanosecond() as i64),
                FieldKind::Double | FieldKind::Float | FieldKind::HalfFloat | FieldKind::ScaledFloat => {
                    out.push_double(value.as_f64().unwrap());
                }
                FieldKind::Keyword | FieldKind::Ip => texts.push(value.as_str().unwrap()),
                FieldKind::GeoPoint => {
                    let (lat, lon) = (value["lat"].as_f64().unwrap(), value["lon"].as_f64().unwrap());
                    out.push_point(rounded(lat, 180.0), rounded(lon, 360.0));
                }
                FieldKind::Binary => {
                    let engine = base64::engine::general_purpose::STANDARD;
                    out.push_bytes(&engine.decode(value.as_str().unwrap()).unwrap());
                }
                FieldKind::DenseVector | FieldKind::ByteVector | FieldKind::BitVector => {
                    let numbers: Vec<f32> =
                        value.as_array().unwrap().iter().map(|v| v.as_f64().unwrap() as f32).collect();
                    out.push_vector(&numbers, None);
                }
                _ => longs.push(value.as_i64().unwrap()),
            }
        }
        longs.sort_unstable();
        longs.into_iter().for_each(|v| out.push_long(v));
        // Addresses are sorted by their bytes, where the old kind comes after `::1`.
        if *kind == FieldKind::Keyword {
            texts.sort_unstable();
        }
        texts.into_iter().for_each(|v| out.push_str(v));
        Ok(())
    }

    fn source(&self, _doc: u32) -> Result<Option<Cow<'_, str>>, String> {
        Ok(Some(Cow::Borrowed(&self.source)))
    }
}
