//! A source in the form Elasticsearch gives one that it puts together from
//! the values of the fields: objects instead of names with dots, and the
//! values of a field together, in the order and the way its column has them.
//! What the fields cannot give back stays as it was sent.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};

use ruskdb_common::{FieldType, Kind, java_text};
use serde_json::{Map, Number, Value};

use crate::document::Node;
use crate::mapper::{DocMapper, MappedField};
use crate::values::{Scalar, base64_text, ip_text};
use crate::written::Written;

/// What the values of a field are taken from.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) enum Form {
    /// Nothing holds them: they stay as they were given.
    #[default]
    Given,
    /// The field with this number stores them one after the other.
    Stored { field: usize },
    /// The column of the field with this number, which is sorted. That can be
    /// a sub-field, which then lacks what is too long for it.
    Column { field: usize, sub_field: bool },
}

/// Which values are to stay as they are, whatever holds them.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) enum Keep {
    #[default]
    None,
    /// Those that are, or are in, a list.
    Arrays,
    All,
}

impl Keep {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "none" => Some(Self::None),
            "arrays" => Some(Self::Arrays),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// The forms of the `fields` that are not sub-fields, by their numbers.
pub(crate) fn forms(fields: &[MappedField]) -> Vec<(usize, Form)> {
    let column = |field: &MappedField| field.fast && !field.keeps_original;
    // A text field's own values are as good as those of its first sub-field
    // that has all of them.
    let mut keywords = HashMap::new();
    for (number, field) in fields.iter().enumerate() {
        if field.sub_field && field.kind == Kind::Keyword && column(field) {
            keywords.entry(field.source.as_str()).or_insert(number);
        }
    }
    // A field whose values go elsewhere too, or come from elsewhere, does not
    // have just those that were given for it.
    let targets: HashSet<&str> = fields.iter().flat_map(|field| field.copies()).collect();
    let form = |(number, field): (usize, &MappedField)| {
        let (stored, own) =
            (Form::Stored { field: number }, Form::Column { field: number, sub_field: false });
        let form = match field.kind {
            _ if field.copies().next().is_some() || targets.contains(field.name.as_str()) => Form::Given,
            Kind::Keyword if field.keeps_original => Form::Given,
            Kind::Keyword | Kind::Text if field.stored => stored,
            Kind::Text if field.fast => own,
            Kind::Text => match keywords.get(field.name.as_str()) {
                Some(keyword) => Form::Column { field: *keyword, sub_field: true },
                None => stored,
            },
            Kind::MatchOnlyText | Kind::SearchAsYouType => stored,
            Kind::TokenCount => Form::Given,
            Kind::Keyword | Kind::Boolean | Kind::Date | Kind::DateNanos | Kind::Ip | Kind::Binary
                if column(field) =>
            {
                own
            }
            kind if kind.is_numeric() && column(field) => own,
            _ => Form::Given,
        };
        (number, form)
    };
    fields.iter().enumerate().filter(|(_, field)| !field.sub_field).map(form).collect()
}

/// What has been found of an object.
#[derive(Default)]
struct Object<'v>(BTreeMap<String, Slot<'v>>);

enum Slot<'v> {
    /// With what else goes by its name in another object of a list. That can
    /// only be if the mapping has neither.
    Object(Object<'v>, Vec<&'v Value>),
    Given(Vec<&'v Value>),
    /// The values of a field that is mapped, one by one.
    Values(&'v Node, Vec<&'v Value>),
}

impl<'v> Object<'v> {
    fn give(&mut self, name: &str, value: &'v Value) {
        match self.0.entry(name.to_string()) {
            Entry::Vacant(free) => drop(free.insert(Slot::Given(vec![value]))),
            Entry::Occupied(mut found) => match found.get_mut() {
                Slot::Given(values) | Slot::Values(_, values) | Slot::Object(_, values) => values.push(value),
            },
        }
    }

    /// The object `name` in this one. `None` if something else is there.
    fn object(&mut self, name: &str) -> Option<&mut Self> {
        let slot =
            self.0.entry(name.to_string()).or_insert_with(|| Slot::Object(Self::default(), Vec::new()));
        match slot {
            Slot::Object(object, _) => Some(object),
            _ => None,
        }
    }

    /// A name with dots that no object of the mapping leads to: its first
    /// part becomes an object, the rest stays together.
    fn give_dotted(&mut self, name: &str, rest: &str, value: &'v Value) {
        match self.object(name) {
            Some(object) => object.give(rest, value),
            None => self.give(&format!("{name}.{rest}"), value),
        }
    }
}

/// A source that is being read.
struct Source<'v> {
    mapper: &'v DocMapper,
    written: Written<'v>,
}

impl<'v> Source<'v> {
    /// The fields of an object. `listed` says whether it is in a list.
    fn object(&self, node: &'v Node, object: &'v Map<String, Value>, listed: bool, out: &mut Object<'v>) {
        for (key, value) in object {
            self.entry(node, key, value, listed, out);
        }
    }

    fn entry(&self, node: &'v Node, key: &str, value: &'v Value, listed: bool, out: &mut Object<'v>) {
        let (name, rest) = key.split_once('.').map_or((key, None), |(name, rest)| (name, Some(rest)));
        match (node.children.get(name), rest) {
            (None, None) => out.give(name, value),
            (Some(child), None) => self.found(child, name, value, listed, out),
            (Some(child), Some(rest)) if !child.disabled && !child.leaf && child.keep != Keep::All => {
                match out.object(name) {
                    Some(object) => self.entry(child, rest, value, listed, object),
                    None => out.give(key, value),
                }
            }
            (_, Some(rest)) => out.give_dotted(name, rest, value),
        }
    }

    /// The value of a field or an object that is mapped.
    fn found(&self, node: &'v Node, name: &str, value: &'v Value, listed: bool, out: &mut Object<'v>) {
        let listed = listed || value.is_array();
        let kept = node.keep == Keep::All || (node.keep == Keep::Arrays && listed);
        match value {
            _ if node.disabled || kept => out.give(name, value),
            _ if node.leaf && node.form == Form::Given => {
                if !value.is_null() {
                    out.give(name, value);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| self.found(node, name, item, true, out)),
            value if node.leaf => match out.0.entry(name.to_string()) {
                Entry::Vacant(free) => drop(free.insert(Slot::Values(node, vec![value]))),
                Entry::Occupied(mut found) => match found.get_mut() {
                    Slot::Values(_, values) | Slot::Given(values) | Slot::Object(_, values) => {
                        values.push(value);
                    }
                },
            },
            Value::Object(fields) => match out.object(name) {
                Some(object) => self.object(node, fields, listed, object),
                None => out.give(name, value),
            },
            _ => {}
        }
    }

    /// Everything that was found, without what there is nothing of.
    fn write(&self, object: Object<'v>) -> Option<Value> {
        let written = object.0.into_iter().filter_map(|(name, slot)| {
            let value = match slot {
                Slot::Object(object, others) => match (self.write(object), others.is_empty()) {
                    (object, true) => object?,
                    (object, false) => object.into_iter().chain(others.into_iter().cloned()).collect(),
                },
                Slot::Given(values) => as_given(values)?,
                Slot::Values(node, values) => self.values(node, values)?,
            };
            Some((name, value))
        });
        let written: Map<String, Value> = written.collect();
        (!written.is_empty()).then_some(Value::Object(written))
    }

    fn values(&self, node: &Node, values: Vec<&Value>) -> Option<Value> {
        let text = |value: &Value| match value.as_f64().filter(|_| value.is_f64()) {
            Some(number) => self.written.number(number).map_or_else(|| java_text(value), str::to_owned),
            None => java_text(value),
        };
        let (mut held, mut left_out) = (Vec::new(), Vec::new());
        let (Form::Column { field, .. } | Form::Stored { field }) = node.form else { return None };
        let field = &self.mapper.fields[field];
        for value in values {
            let is_text = matches!(field.field_type, FieldType::Keyword | FieldType::Text);
            let taken = match (value, is_text) {
                (Value::Number(_) | Value::Bool(_), true) => field.taken(&Value::String(text(value))),
                _ if field.kind == Kind::Binary => field.reading().read(value),
                _ => field.taken(value),
            };
            match taken {
                Ok(Some(scalar)) => held.push(scalar),
                Ok(None) => {}
                Err(_) if is_text && !value.is_object() => left_out.push(Value::String(text(value))),
                Err(_) => left_out.push(value.clone()),
            }
        }
        let first = matches!(node.form, Form::Column { sub_field: true, .. });
        if let Form::Column { .. } = node.form {
            held.sort_by(|a, b| order(a).cmp(&order(b)));
            // Columns of numbers have them as often as they were given.
            if !matches!(held.first(), Some(scalar) if is_number(scalar)) {
                held.dedup();
            }
        }
        if !first {
            left_out.sort_by_key(|value| (value.is_string(), value.is_string().then(|| java_text(value))));
            if field.field_type == FieldType::Keyword {
                left_out.dedup();
            }
        }
        let held: Vec<Value> = held.into_iter().filter_map(|scalar| shown(field, scalar)).collect();
        let (mut all, rest) = if first { (left_out, held) } else { (held, left_out) };
        all.extend(rest);
        match all.len() {
            0 | 1 => all.pop(),
            _ => Some(all.into()),
        }
    }
}

fn is_number(scalar: &Scalar) -> bool {
    !matches!(scalar, Scalar::Text(_) | Scalar::Ip(_) | Scalar::Binary(_))
}

/// What was given at one place, or, if that is in a list, at several.
fn as_given(mut values: Vec<&Value>) -> Option<Value> {
    if values.len() < 2 {
        return values.pop().cloned();
    }
    let mut all = Vec::with_capacity(values.len());
    for value in values {
        match value {
            Value::Array(items) => all.extend(items.iter().cloned()),
            value => all.push(value.clone()),
        }
    }
    Some(all.into())
}

/// By which the values in a column are sorted.
fn order(scalar: &Scalar) -> (i128, &[u8]) {
    match scalar {
        Scalar::Text(text) => (0, text.as_bytes()),
        Scalar::Binary(bytes) => (0, bytes),
        Scalar::Long(n) | Scalar::Date(n) => ((*n).into(), &[]),
        Scalar::UnsignedLong(n) => ((*n).into(), &[]),
        Scalar::Boolean(b) => (i128::from(*b), &[]),
        // Its bits, so that those of a larger number are a larger one.
        Scalar::Double(n) => {
            let bits = n.to_bits() as i64;
            ((bits ^ (((bits >> 63) as u64) >> 1) as i64).into(), &[])
        }
        // An address has more than fits, but is ordered the same without
        // its sign.
        Scalar::Ip(ip) => ((u128::from(*ip) ^ (1 << 127)) as i128, &[]),
    }
}

fn shown(field: &MappedField, scalar: Scalar) -> Option<Value> {
    Some(match scalar {
        Scalar::Text(text) => text.into(),
        Scalar::Long(n) => n.into(),
        Scalar::UnsignedLong(n) => n.into(),
        // With as many digits as a number of its size needs.
        Scalar::Double(n) if matches!(field.kind, Kind::Float | Kind::HalfFloat) => {
            Number::from_f64((n as f32).to_string().parse().ok()?)?.into()
        }
        Scalar::Double(n) => Number::from_f64(n)?.into(),
        Scalar::Boolean(b) => b.into(),
        Scalar::Date(nanos) => field.reading().format.format(nanos.into(), None).ok()?.into(),
        Scalar::Ip(ip) => ip_text(ip).into(),
        Scalar::Binary(bytes) => base64_text(&bytes).into(),
    })
}

impl DocMapper {
    /// The document `value` in the form of a synthetic source. `raw` is the
    /// text it was parsed from.
    pub fn synthetic(&self, raw: &str, value: &Value) -> Value {
        let (Value::Object(object), root) = (value, self.root()) else { return value.clone() };
        if root.disabled || root.keep == Keep::All {
            return value.clone();
        }
        let source = Source { mapper: self, written: Written::new(raw) };
        let mut out = Object::default();
        source.object(root, object, false, &mut out);
        source.write(out).unwrap_or_else(|| Value::Object(Map::new()))
    }
}

#[cfg(test)]
mod tests {
    use ruskdb_common::{IndexConfig, Mapping};
    use serde_json::json;

    use super::*;

    fn rewrite(mapping: &Value, setting: Option<&str>, document: &str) -> Value {
        let mapping = Mapping::from_request(mapping).unwrap();
        let mut config = IndexConfig { mapping, ..ruskdb_testkit::index_config("i", &[], None) };
        if let Some(keep) = setting {
            config.settings.insert("mapping.synthetic_source_keep".into(), keep.into());
        }
        let mapper = DocMapper::new(&config).unwrap();
        mapper.synthetic(document, &serde_json::from_str(document).unwrap())
    }

    /// What Elasticsearch 9.6 answers to the same.
    #[test]
    fn values_have_the_form_of_their_columns() {
        let ignores = json!({ "type": "keyword", "ignore_above": 2 });
        for (field, given, expected) in [
            (json!({ "type": "long" }), "[3,1,\"3\",2.9]", json!([1, 2, 3, 3])),
            (json!({ "type": "double" }), "[1,-0.5,1e3]", json!([-0.5, 1.0, 1000.0])),
            (json!({ "type": "float" }), "[1.1]", json!(1.1)),
            (json!({ "type": "scaled_float", "scaling_factor": 10 }), "1.26", json!(1.3)),
            (json!({ "type": "boolean" }), "[true,false,\"true\"]", json!([false, true, true])),
            (
                json!({ "type": "date" }),
                "[\"2024-01-02\",5]",
                json!(["1970-01-01T00:00:00.005Z", "2024-01-02T00:00:00.000Z"]),
            ),
            (json!({ "type": "date", "format": "yyyy-MM-dd" }), "\"2024-01-02\"", json!("2024-01-02")),
            (
                json!({ "type": "ip" }),
                "[\"2001:db8::1\",\"10.0.0.1\",\"::1\",\"10.0.0.1\"]",
                json!(["::1", "10.0.0.1", "2001:db8::1"]),
            ),
            (
                json!({ "type": "keyword" }),
                "[\"b\",1.50,\"a\",\"b\",null,true]",
                json!(["1.50", "a", "b", "true"]),
            ),
            (json!({ "type": "keyword", "store": true }), "[\"b\",\"a\",\"b\"]", json!(["b", "a", "b"])),
            (json!({ "type": "keyword", "normalizer": "lowercase" }), "[\"B\",\"a\"]", json!(["a", "b"])),
            (json!({ "type": "integer", "null_value": 7 }), "[1,null]", json!([1, 7])),
            (json!({ "type": "binary", "doc_values": true }), "[\"AAEC\",\"AA==\"]", json!(["AA==", "AAEC"])),
            (
                json!({ "type": "text", "fields": { "k": { "type": "keyword" } } }),
                "[\"b\",\"a\",\"b\"]",
                json!(["a", "b"]),
            ),
            (json!({ "type": "text", "doc_values": true }), "[\"b\",\"a\",\"b\"]", json!(["a", "b"])),
            // These the fields cannot give back.
            (json!({ "type": "text" }), "[\"b\",\"a\",\"b\"]", json!(["b", "a", "b"])),
            (json!({ "type": "long", "doc_values": false }), "[2,1]", json!([2, 1])),
            (
                json!({ "type": "long", "ignore_malformed": true }),
                "[\"x\",2,true,1]",
                json!([1, 2, true, "x"]),
            ),
            (ignores.clone(), "[\"long\",\"b\",\"a\",\"long\"]", json!(["a", "b", "long"])),
            (
                json!({ "type": "text", "fields": { "k": ignores } }),
                "[\"b\",\"long\",\"a\"]",
                json!(["long", "a", "b"]),
            ),
            (json!({ "type": "keyword", "copy_to": "g" }), "[\"b\",\"a\"]", json!(["b", "a"])),
            (
                json!({ "type": "keyword", "synthetic_source_keep": "all" }),
                "[\"b\",\"a\"]",
                json!(["b", "a"]),
            ),
            (
                json!({ "type": "keyword", "synthetic_source_keep": "arrays" }),
                "[\"b\",\"a\"]",
                json!(["b", "a"]),
            ),
        ] {
            let mapping = json!({ "properties": { "f": field, "g": { "type": "keyword" } } });
            assert_eq!(
                rewrite(&mapping, None, &format!(r#"{{"f":{given}}}"#)),
                json!({ "f": expected }),
                "{mapping}"
            );
        }
    }

    #[test]
    fn objects_are_put_together_and_nothing_else_is_lost() {
        let mapping = json!({ "dynamic": false, "properties": {
            "o": { "properties": { "a": { "type": "keyword" }, "p": { "properties": { "n": { "type": "long" } } } } },
            "off": { "type": "object", "enabled": false },
            "kept": { "synthetic_source_keep": "arrays", "properties": { "a": { "type": "keyword" } } },
        }});
        for (given, expected) in [
            (json!({ "o.a": "x", "o": { "p.n": 1 } }), json!({ "o": { "a": "x", "p": { "n": 1 } } })),
            (
                json!({ "o": [{ "a": ["y", "x"] }, { "a": "z", "p": { "n": 2 } }, { "p": [{ "n": 1 }] }] }),
                json!({ "o": { "a": ["x", "y", "z"], "p": { "n": [1, 2] } } }),
            ),
            (json!({ "o": { "a": [], "p": {} }, "off": null }), json!({ "off": null })),
            (json!({ "off": [{ "b": [2, 1], "e": {} }] }), json!({ "off": [{ "b": [2, 1], "e": {} }] })),
            (
                json!({ "kept": [{ "a": "y" }, { "a": "x" }] }),
                json!({ "kept": [{ "a": "y" }, { "a": "x" }] }),
            ),
            (json!({ "kept": { "a": "y" } }), json!({ "kept": { "a": "y" } })),
            // Names that are not mapped.
            (
                json!({ "u.v.w": [2, 1], "o": { "u": {} } }),
                json!({ "u": { "v.w": [2, 1] }, "o": { "u": {} } }),
            ),
            (json!({ "o": [{ "u": 2 }, { "u": [1, 3] }] }), json!({ "o": { "u": [2, 1, 3] } })),
            (json!({ "o": [{ "u.v": 1 }, { "u": 2 }] }), json!({ "o": { "u": [{ "v": 1 }, 2] } })),
            (json!({ "o": [{ "u": 2 }, { "u.v": 1 }] }), json!({ "o": { "u": 2, "u.v": 1 } })),
            (json!({}), json!({})),
        ] {
            let once = rewrite(&mapping, None, &given.to_string());
            assert_eq!(once, expected, "{given}");
            assert_eq!(rewrite(&mapping, None, &once.to_string()), once, "{given}");
        }
        let given = json!({ "o": [{ "a": "y" }, { "a": "x" }] });
        assert_eq!(rewrite(&mapping, Some("arrays"), &given.to_string()), given);
        let kept = json!({ "synthetic_source_keep": "all", "properties": {} });
        assert_eq!(rewrite(&kept, None, r#"{"b":[{}]}"#), json!({ "b": [{}] }));
    }
}
