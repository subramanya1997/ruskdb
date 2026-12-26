//! The options of `dense_vector` fields.
//!
//! Elasticsearch has many ways to index vectors, and its clients name them in
//! mappings. This engine has its own, so which one is named makes no
//! difference to how vectors are found; the options are checked, kept and
//! changed by the same rules all the same, so that what works with one works
//! with the other.

use ruskdb_vector::{Element, Similarity, Space};
use serde_json::{Map, Value, json};

use crate::kind::mapping_error;
use crate::mapping::{FieldMapping, Mapping, java_text};
use crate::{Error, Kind, Problem, Result};

/// Vectors with fewer dimensions are quantized to bytes unless a mapping says
/// otherwise, others to bits.
const DIMS_FOR_BITS: usize = 384;
const LEAST_DIMS_FOR_BITS: usize = 64;

/// What a mapping says about a field of vectors.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DenseVector {
    pub element: Element,
    /// Not known before the first document that has a vector.
    pub dims: Option<usize>,
    /// Without it vectors are only there to be read.
    pub indexed: bool,
    pub similarity: Similarity,
    /// Whether a `knn` query compares every vector there is.
    pub flat: bool,
    /// Whether candidates are compared by less than their vectors at first,
    /// so that comparing them again can make a difference.
    pub quantized: bool,
    /// How many times more candidates than results are compared exactly.
    pub oversample: Option<f32>,
}

impl DenseVector {
    pub fn of(field: &FieldMapping) -> Option<Self> {
        if field.kind != Kind::DenseVector {
            return None;
        }
        let element = field.text("element_type").and_then(Element::parse).unwrap_or(Element::Float);
        let default = if element == Element::Bit { Similarity::L2Norm } else { Similarity::Cosine };
        let index = field.options.get("index_options");
        let kind = index.and_then(|index| index["type"].as_str()).unwrap_or("hnsw");
        Some(Self {
            element,
            dims: field.options.get("dims").and_then(Value::as_u64).map(|dims| dims as usize),
            indexed: field.flag("index", true),
            similarity: field.text("similarity").and_then(Similarity::parse).unwrap_or(default),
            flat: kind == "flat" || kind.ends_with("_flat"),
            quantized: !matches!(kind, "flat" | "hnsw"),
            oversample: index
                .and_then(|index| index["rescore_vector"]["oversample"].as_f64())
                .map(|oversample| oversample as f32),
        })
    }

    /// Whether the lengths that its vectors had before they were rounded are
    /// kept for scripts. Those that are found by their direction have theirs
    /// anyway.
    pub fn keeps_lengths(&self) -> bool {
        self.element == Element::Bfloat16 && !self.indexed
    }

    /// What its vectors have in common as they are stored. Those that are
    /// only read may be anything that a similarity could refuse.
    pub fn space(&self) -> Option<Space> {
        let similarity = if self.indexed { self.similarity } else { Similarity::MaxInnerProduct };
        Some(Space { element: self.element, similarity, dims: self.dims? })
    }
}

impl Mapping {
    /// Says of each field of vectors what its numbers are stored as, unless
    /// that is what a mapping without a word about it means in all indexes.
    pub fn settle_elements(&mut self, usual: Element) {
        self.properties.values_mut().for_each(|field| field.settle_element(usual));
    }
}

impl FieldMapping {
    /// See [`Mapping::settle_elements`].
    pub fn settle_element(&mut self, usual: Element) {
        if self.kind == Kind::DenseVector {
            let element = self.options.entry("element_type").or_insert_with(|| usual.name().into());
            if usual == Element::Float && *element == Element::Float.name() {
                self.options.remove("element_type");
            }
        }
        for field in self.properties.values_mut().chain(self.fields.values_mut()) {
            field.settle_element(usual);
        }
    }

    /// A field of vectors whose dimensions a first document told.
    pub fn with_dims(&self, dims: usize, path: &str) -> Result<Self> {
        let mut field = self.clone().with("dims", dims);
        settle(&mut field, path)?;
        Ok(field)
    }

    /// Whether `new` is this field with what a first document told: its
    /// dimensions, or the value that all documents have.
    pub(crate) fn is_completed_by(&self, new: &FieldMapping) -> bool {
        let told = |field: &FieldMapping| match field.kind {
            Kind::ConstantKeyword => Some(field.constant().is_some()),
            _ => DenseVector::of(field).map(|vector| vector.dims.is_some()),
        };
        self.kind == new.kind && told(self) == Some(false) && told(new) == Some(true)
    }
}

/// Checks the options of a field of vectors, and adds what holds where they
/// say nothing.
pub(crate) fn settle(field: &mut FieldMapping, path: &str) -> Result<()> {
    let options = &mut field.options;
    let element = match options.get("element_type") {
        None => Element::Float,
        Some(name) => name.as_str().and_then(Element::parse).ok_or_else(|| {
            let known: Vec<&str> = Element::ALL.iter().map(|element| element.name()).collect();
            let name = java_text(name);
            mapping_error(format!(
                "invalid element_type [{name}]; available types are [{}]",
                known.join(", ")
            ))
        })?,
    };
    let dims = options.get("dims").map(|dims| read_dims(dims, element, path)).transpose()?;
    let indexed = options.get("index").and_then(Value::as_bool).unwrap_or(true);
    let similarity = options.remove("similarity");
    let index = options.remove("index_options").filter(|index| !index.is_null());
    options.insert("index".into(), indexed.into());
    if !indexed {
        for (option, given) in [("similarity", similarity.is_some()), ("index_options", index.is_some())] {
            if given {
                return Err(refused(format!(
                    "Field [{option}] can only be specified for a field of type [dense_vector] when it is indexed"
                )));
            }
        }
        return Ok(());
    }
    let similarity = match similarity.filter(|similarity| !similarity.is_null()) {
        None if element == Element::Bit => Similarity::L2Norm,
        None => Similarity::Cosine,
        Some(name) => name.as_str().and_then(Similarity::parse).ok_or_else(|| {
            let known: Vec<&str> = Similarity::ALL.iter().map(|similarity| similarity.name()).collect();
            mapping_error(format!(
                "Unknown value [{}] for field [similarity] - accepted values are [{}]",
                java_text(&name),
                known.join(", ")
            ))
        })?,
    };
    if element == Element::Bit && similarity != Similarity::L2Norm {
        return Err(refused("The [l2_norm] similarity is the only supported similarity for bit vectors"));
    }
    options.insert("similarity".into(), similarity.name().into());
    let index = match (index, dims) {
        (Some(index), _) => Some(read_index(index, element, dims, path)?),
        (None, Some(dims)) if element.is_float() => {
            Some(json!({"type": if dims < DIMS_FOR_BITS { "int8_hnsw" } else { "bbq_hnsw" }}))
                .map(|index| read_index(index, element, Some(dims), path))
                .transpose()?
        }
        _ => None,
    };
    if let Some(index) = index {
        options.insert("index_options".into(), index);
    }
    Ok(())
}

/// Nonsense that Elasticsearch finds while it builds the field.
fn refused(reason: impl Into<String>) -> Error {
    caused("illegal_argument_exception", reason)
}

fn caused(kind: &'static str, reason: impl Into<String>) -> Error {
    let reason = reason.into();
    Problem::bad("mapper_parsing_exception", reason.clone()).because(Problem::bad(kind, reason)).into()
}

fn read_dims(value: &Value, element: Element, path: &str) -> Result<usize> {
    let Some(dims) = value.as_i64() else {
        return Err(mapping_error(format!(
            "Property [dims] on field [{path}] must be an integer but got [{}]",
            java_text(value)
        )));
    };
    let (least, most) = element.dims();
    let dims = match usize::try_from(dims) {
        Ok(dims) if (least..=most).contains(&dims) => dims,
        _ => {
            return Err(mapping_error(format!(
                "The number of dimensions should be in the range [{least}, {most}] but was [{dims}]"
            )));
        }
    };
    if element == Element::Bit && dims % 8 != 0 {
        return Err(mapping_error(format!(
            "The number of dimensions for should be a multiple of 8 but was [{dims}]"
        )));
    }
    Ok(dims)
}

/// A way to index vectors, and what it can be told.
struct Way {
    name: &'static str,
    options: &'static [&'static str],
}

const WAYS: &[Way] = &[
    Way { name: "hnsw", options: &["m", "ef_construction", "flat_index_threshold"] },
    Way { name: "int8_hnsw", options: QUANTIZED_GRAPH },
    Way { name: "int4_hnsw", options: QUANTIZED_GRAPH },
    Way {
        name: "bbq_hnsw",
        options: &["m", "ef_construction", "rescore_vector", "on_disk_rescore", "flat_index_threshold"],
    },
    Way { name: "flat", options: &[] },
    Way { name: "int8_flat", options: &["confidence_interval", "rescore_vector"] },
    Way { name: "int4_flat", options: &["confidence_interval", "rescore_vector"] },
    Way { name: "bbq_flat", options: &["rescore_vector"] },
    Way {
        name: "bbq_disk",
        options: &[
            "cluster_size",
            "flat_index_threshold",
            "default_visit_percentage",
            "on_disk_rescore",
            "rescore_vector",
            "bits",
        ],
    },
];

const QUANTIZED_GRAPH: &[&str] = &[
    "m",
    "ef_construction",
    "confidence_interval",
    "rescore_vector",
    "on_disk_rescore",
    "flat_index_threshold",
];

/// Whether a field indexed one way may from now on be indexed another.
fn may_become(old: &str, new: &str) -> bool {
    let graph = ["hnsw", "int8_hnsw", "int4_hnsw", "bbq_hnsw"];
    let place = |name: &str| graph.iter().position(|graph| *graph == name);
    old == new
        || match (old, place(old), place(new)) {
            // To fewer bits, never to more.
            (_, Some(old), Some(new)) => old < new,
            ("flat", ..) => true,
            ("int8_flat", _, new_graph) => new_graph.is_some() || new == "int4_flat" || new == "bbq_flat",
            ("int4_flat", _, new_graph) => new_graph.is_some() || new == "bbq_flat",
            ("bbq_flat", ..) => new == "bbq_hnsw",
            _ => false,
        }
}

fn read_index(value: Value, element: Element, dims: Option<usize>, path: &str) -> Result<Value> {
    let Value::Object(mut given) = value else {
        return Err(caused(
            "class_cast_exception",
            format!("[index_options] of [{path}] has to be an object"),
        ));
    };
    let Some(kind) = given.remove("type").filter(|kind| !kind.is_null()) else {
        return Err(mapping_error("[index_options] requires field [type] to be configured"));
    };
    let Some(way) = WAYS.iter().find(|way| kind.as_str() == Some(way.name)) else {
        return Err(mapping_error(format!(
            "Unknown vector index options type [{}] for field [{path}]",
            java_text(&kind)
        )));
    };
    let name = way.name;
    let takes = |option: &str| way.options.contains(&option);
    let mut out = Map::new();
    out.insert("type".into(), name.into());
    let mut take = |option: &str| match takes(option) {
        true => given.remove(option).filter(|value| !value.is_null()),
        false => None,
    };
    for (option, default) in [("m", 16), ("ef_construction", 100)] {
        if takes(option) {
            let value = take(option).map(|value| whole(&value)).transpose()?;
            out.insert(option.into(), value.unwrap_or(default).into());
        }
    }
    if let Some(interval) = take("confidence_interval") {
        out.insert("confidence_interval".into(), decimal(&interval)?.into());
    }
    if takes("cluster_size") {
        let size = take("cluster_size").map(|size| whole(&size)).transpose()?.unwrap_or(384);
        if !(64..=65536).contains(&size) {
            return Err(refused(format!("cluster_size must be between 64 and 65536, got: {size}")));
        }
        out.insert("cluster_size".into(), size.into());
    }
    if let Some(threshold) = take("flat_index_threshold") {
        let threshold = whole(&threshold)?;
        if name == "bbq_disk" && threshold < -1 {
            return Err(refused(format!(
                "flat_index_threshold must be -1 (dynamic), 0 (disabled), or > 0, got: {threshold} for field \
                 [{path}]"
            )));
        }
        if threshold >= 0 {
            out.insert("flat_index_threshold".into(), threshold.into());
        }
    }
    let mut bits = None;
    if name == "bbq_disk" {
        out.entry("flat_index_threshold").or_insert((-1).into());
        let share = take("default_visit_percentage").map(|share| decimal(&share)).transpose()?.unwrap_or(0.0);
        if !(0.0..=100.0).contains(&share) {
            return Err(refused(format!(
                "default_visit_percentage must be between 0.0 and 100.0, got: {share:?} for field [{path}]"
            )));
        }
        out.insert("default_visit_percentage".into(), share.into());
        let given = take("bits").map(|bits| whole(&bits)).transpose()?.unwrap_or(1);
        if ![1, 2, 4, 7].contains(&given) {
            return Err(refused(format!("'bits' must be 1, 2, 4 or 7, got: {given} for field [{path}]")));
        }
        out.insert("bits".into(), given.into());
        bits = Some(given);
    }
    if let Some(rescore) = take("rescore_vector") {
        out.insert("rescore_vector".into(), json!({"oversample": read_oversample(&rescore)?}));
    } else if matches!(name, "bbq_hnsw" | "bbq_flat") || bits == Some(1) {
        out.insert("rescore_vector".into(), json!({"oversample": 3.0}));
    }
    // Said about any of them, the first as long as it is not wanted.
    for option in ["on_disk_rescore", "on_disk_merge"] {
        if !given.remove(option).map_or(Ok(false), |value| flag(&value))? {
            continue;
        }
        if option == "on_disk_rescore" && !takes(option) {
            return Err(refused("on_disk_rescore is only supported for indexed and quantized vector types"));
        }
        out.insert(option.into(), true.into());
    }
    if !given.is_empty() {
        let given: Vec<String> =
            given.iter().map(|(name, value)| format!(" [{name} : {}]", java_text(value))).collect();
        return Err(mapping_error(format!(
            "Mapping definition for [{path}] has unsupported parameters: {}",
            given.concat()
        )));
    }
    if !element.is_float() && !matches!(name, "hnsw" | "flat") {
        return Err(refused(format!(
            "[element_type] cannot be [{}] when using index type [{name}]",
            element.name()
        )));
    }
    if let Some(dims) = dims {
        if name.starts_with("int4") && dims % 2 != 0 {
            return Err(refused(format!("{name} only supports even dimensions; provided={dims}")));
        }
        if matches!(name, "bbq_hnsw" | "bbq_flat") && dims < LEAST_DIMS_FOR_BITS {
            return Err(refused(format!(
                "{name} does not support dimensions fewer than {LEAST_DIMS_FOR_BITS}; provided={dims}"
            )));
        }
    }
    Ok(Value::Object(out))
}

/// Whether something is wanted, which `null` leaves open.
fn flag(value: &Value) -> Result<bool> {
    match value {
        Value::Null => Ok(false),
        Value::Bool(wanted) => Ok(*wanted),
        Value::String(text) if text == "true" => Ok(true),
        Value::String(text) if text == "false" => Ok(false),
        other => Err(refused(format!(
            "Failed to parse value [{}] as only [true] or [false] are allowed.",
            java_text(other)
        ))),
    }
}

fn read_oversample(value: &Value) -> Result<f64> {
    let Value::Object(rescore) = value else {
        return Err(caused("parse_exception", "rescore_vector should be a map"));
    };
    let oversample = match rescore.get("oversample") {
        None | Some(Value::Null) => {
            return Err(refused("Invalid rescore_vector value. Missing required field oversample"));
        }
        Some(oversample) => decimal(oversample)?,
    };
    if oversample != 0.0 && (oversample.is_nan() || oversample < 1.0) {
        return Err(refused("oversample must be greater than 1 or exactly 0"));
    }
    if oversample > 10.0 {
        return Err(refused("oversample must be less than or equal to 10"));
    }
    Ok(oversample)
}

/// A whole number, given as one or as text.
fn whole(value: &Value) -> Result<i64> {
    let found = match value {
        Value::Number(number) => match (number.as_i64(), number.as_f64()) {
            (Some(whole), _) => whole,
            (None, Some(number)) if number.fract() != 0.0 => {
                return Err(refused(format!("{number:?} is not an integer value")));
            }
            (None, number) => number.unwrap_or(f64::INFINITY) as i64,
        },
        other => {
            let text = java_text(other);
            text.parse()
                .map_err(|_| caused("number_format_exception", format!("For input string: \"{text}\"")))?
        }
    };
    if i32::try_from(found).is_err() {
        return Err(caused("arithmetic_exception", "integer overflow"));
    }
    Ok(found)
}

fn decimal(value: &Value) -> Result<f64> {
    let text = java_text(value);
    match text.parse::<f64>() {
        Ok(number) if number.is_finite() => Ok(number),
        _ => Err(caused("number_format_exception", format!("For input string: \"{text}\""))),
    }
}

/// Takes over what `new` says about a field of vectors that may have
/// documents.
pub(crate) fn merge(old: &mut FieldMapping, new: &FieldMapping, path: &str) -> Result<()> {
    let mut lines = Vec::new();
    let said = |field: &FieldMapping, option: &str| match field.options.get(option) {
        None if option == "element_type" => Element::Float.name().to_string(),
        None => "null".into(),
        Some(value) => java_text(value),
    };
    for option in ["dims", "element_type", "index", "similarity", "index_options"] {
        let (before, after) = (old.options.get(option), new.options.get(option));
        let allowed = match (option, before, after) {
            (_, before, after) if before == after => true,
            // Told by now.
            ("dims", None, _) => true,
            ("index_options", Some(before), Some(after)) => {
                let name = |index: &Value| index["type"].as_str().unwrap_or_default().to_string();
                let links = |index: &Value| index["m"].as_i64();
                may_become(&name(before), &name(after))
                    && links(before).zip(links(after)).is_none_or(|(before, after)| before <= after)
            }
            ("index_options", ..) => true,
            _ => false,
        };
        if !allowed {
            lines.push(format!(
                "\n\tCannot update parameter [{option}] from [{}] to [{}]",
                said(old, option),
                said(new, option)
            ));
        }
    }
    if lines.is_empty() {
        old.options = new.options.clone();
        return Ok(());
    }
    Err(Problem::bad(
        "illegal_argument_exception",
        format!("Mapper for [{path}] conflicts with existing mapper:{}", lines.concat()),
    )
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Mapping;

    fn field(options: Value) -> Result<FieldMapping> {
        let mut field = json!({"type": "dense_vector"});
        field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        let mapping = Mapping::from_request(&json!({"properties": {"v": field}}))?;
        Ok(mapping.properties["v"].clone())
    }

    fn reason(options: Value) -> String {
        field(options).unwrap_err().to_string()
    }

    #[test]
    fn what_is_not_said_is_filled_in() {
        for (given, wanted) in [
            (json!({}), json!({"index": true, "similarity": "cosine"})),
            (
                json!({"dims": 383}),
                json!({"dims": 383, "index": true, "similarity": "cosine",
                    "index_options": {"type": "int8_hnsw", "m": 16, "ef_construction": 100}}),
            ),
            (
                json!({"dims": 384, "element_type": "float", "similarity": null, "index_options": null}),
                json!({"dims": 384, "element_type": "float", "index": true, "similarity": "cosine", "index_options":
                    {"type": "bbq_hnsw", "m": 16, "ef_construction": 100, "rescore_vector": {"oversample": 3.0}}}),
            ),
            (
                json!({"dims": 16, "element_type": "bit"}),
                json!({"dims": 16, "element_type": "bit", "index": true, "similarity": "l2_norm"}),
            ),
            (json!({"dims": 3, "index": "false"}), json!({"dims": 3, "index": false})),
            (
                json!({"dims": 3, "index_options": {"type": "bbq_disk", "bits": 4, "on_disk_rescore": "true"}}),
                json!({"dims": 3, "index": true, "similarity": "cosine", "index_options": {"type": "bbq_disk",
                    "cluster_size": 384, "flat_index_threshold": -1, "default_visit_percentage": 0.0, "bits": 4,
                    "on_disk_rescore": true}}),
            ),
            (
                json!({"index_options": {"type": "flat", "on_disk_merge": true, "on_disk_rescore": null}}),
                json!({"index": true, "similarity": "cosine",
                    "index_options": {"type": "flat", "on_disk_merge": true}}),
            ),
        ] {
            let found = field(given.clone()).unwrap();
            assert_eq!(Value::Object(found.options.clone()), wanted, "{given}");
            // As it is after it has been stored.
            let stored: FieldMapping = serde_json::from_value(serde_json::to_value(&found).unwrap()).unwrap();
            assert_eq!(stored, found);
        }
    }

    #[test]
    fn what_numbers_are_stored_as_depends_on_the_index() {
        let settled = |given: Value, usual| {
            let mut object = FieldMapping::new(Kind::Object);
            object.properties.insert("v".into(), field(given).unwrap());
            object.settle_element(usual);
            object.properties["v"].options.get("element_type").cloned()
        };
        for (given, plain, short) in [
            (json!({}), None, Some("bfloat16")),
            (json!({"element_type": "float"}), None, Some("float")),
            (json!({"element_type": "bfloat16"}), Some("bfloat16"), Some("bfloat16")),
            (json!({"element_type": "bit"}), Some("bit"), Some("bit")),
        ] {
            assert_eq!(settled(given.clone(), Element::Float), plain.map(Value::from), "{given}");
            assert_eq!(settled(given.clone(), Element::Bfloat16), short.map(Value::from), "{given}");
        }
    }

    #[test]
    fn nonsense_is_refused() {
        for (options, wanted) in [
            (json!({"dims": 4097}), "should be in the range [1, 4096] but was [4097]"),
            (json!({"dims": -1}), "but was [-1]"),
            (json!({"dims": "5"}), "must be an integer but got [5]"),
            (json!({"dims": 41, "element_type": "bit"}), "multiple of 8 but was [41]"),
            (json!({"element_type": "half"}), "available types are [byte, bfloat16, bit, float]"),
            (json!({"similarity": "l2"}), "[l2_norm, cosine, dot_product, max_inner_product]"),
            (json!({"index": false, "similarity": "cosine"}), "Field [similarity] can only be"),
            (json!({"store": true}), "unknown parameter [store] on mapper [v] of type [dense_vector]"),
            (json!({"index_options": {}}), "requires field [type]"),
            (json!({"index_options": {"type": "HNSW"}}), "Unknown vector index options type [HNSW]"),
            (json!({"index_options": {"type": "flat", "m": 8}}), "unsupported parameters:  [m : 8]"),
            (json!({"index_options": {"type": "hnsw", "m": 1.5}}), "1.5 is not an integer value"),
            (json!({"index_options": {"type": "hnsw", "m": 1e300}}), "integer overflow"),
            (
                json!({"index_options": {"type": "int8_hnsw", "rescore_vector": {"oversample": 0.5}}}),
                "oversample must be greater than 1 or exactly 0",
            ),
            (
                json!({"index_options": {"type": "flat", "on_disk_merge": 1}}),
                "parse value [1] as only [true]",
            ),
            (json!({"dims": 5, "index_options": {"type": "int4_flat"}}), "even dimensions; provided=5"),
            (json!({"dims": 5, "index_options": {"type": "bbq_flat"}}), "fewer than 64; provided=5"),
            (
                json!({"element_type": "byte", "index_options": {"type": "int8_flat"}}),
                "[element_type] cannot be [byte] when using index type [int8_flat]",
            ),
        ] {
            let found = reason(options.clone());
            assert!(found.contains(wanted), "{options}: {found}");
        }
    }

    #[test]
    fn only_some_changes_are_allowed() {
        let indexed = |index: Value| field(json!({"dims": 64, "index_options": index})).unwrap();
        let change = |old: &FieldMapping, new: &FieldMapping| merge(&mut old.clone(), new, "v");
        let names: Vec<&str> = WAYS.iter().map(|way| way.name).collect();
        let allowed = ["YYYY·····", "·YYY·····", "··YY·····", "···Y·····", "YYYYYYYYY"].into_iter().chain([
            "YYYY·YYY·",
            "YYYY··YY·",
            "···Y···Y·",
            "········Y",
        ]);
        for (old, allowed) in names.iter().zip(allowed) {
            for (new, allowed) in names.iter().zip(allowed.chars()) {
                let result = change(&indexed(json!({"type": old})), &indexed(json!({"type": new})));
                assert_eq!(result.is_ok(), allowed == 'Y', "{old} to {new}");
            }
        }
        let links = |m: u32| indexed(json!({"type": "hnsw", "m": m}));
        assert!(change(&links(16), &links(32)).is_ok());
        assert!(change(&links(16), &links(8)).is_err());

        let unknown = field(json!({})).unwrap();
        let known = unknown.with_dims(5, "v").unwrap();
        assert_eq!(known, field(json!({"dims": 5})).unwrap());
        assert!(unknown.is_completed_by(&known) && !known.is_completed_by(&known));
        assert!(change(&unknown, &known).is_ok());
        assert_eq!(
            change(&known, &field(json!({"dims": 6, "similarity": "l2_norm"})).unwrap())
                .unwrap_err()
                .to_string(),
            "Mapper for [v] conflicts with existing mapper:\n\tCannot update parameter [dims] from [5] to \
             [6]\n\tCannot update parameter [similarity] from [cosine] to [l2_norm]"
        );
        let odd = field(json!({"index_options": {"type": "int4_hnsw"}})).unwrap();
        assert!(odd.with_dims(5, "v").is_err());
    }
}
