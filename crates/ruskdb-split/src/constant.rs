//! Fields with one value for all documents of an index, which the mapping
//! has. Nothing is indexed for them: what a document says is only compared.

use ruskdb_common::{Error, FieldMapping, Kind, Leaf, MOST_CONSTANT_BYTES, Result, java_text, token};
use serde_json::Value;

use crate::document::unreadable;

/// A field of the type `constant_keyword`.
#[derive(Debug, Clone)]
pub struct ConstantField {
    pub name: String,
    /// The key in documents, which for a sub-field is that of its parent.
    pub(crate) source: String,
    mapping: FieldMapping,
}

impl ConstantField {
    /// `None` for fields of other types.
    pub(crate) fn new(leaf: &Leaf<'_>) -> Result<Option<Self>> {
        if leaf.field.kind != Kind::ConstantKeyword {
            return Ok(None);
        }
        if leaf.sub_field && leaf.field.constant().is_none() {
            return Err(Error::invalid(format!(
                "field [{}]: type [constant_keyword] without a [value] is not supported yet in [fields]",
                leaf.path
            )));
        }
        let (name, source) = (leaf.path.clone(), leaf.source.clone());
        Ok(Some(Self { name, source, mapping: leaf.field.clone() }))
    }

    /// The value of every document, if one has told it by now.
    pub fn value(&self) -> Option<&str> {
        self.mapping.constant()
    }

    pub(crate) fn is_sub_field(&self) -> bool {
        self.name != self.source
    }

    /// Takes the value that the document `id` has.
    pub(crate) fn take(&self, id: &str, value: &Value) -> Result<Option<FieldMapping>> {
        take(&self.name, &self.mapping, id, value)
    }
}

/// Refuses `value` unless it is the one of the field `name`. If there is none
/// yet, it is from now on, and the field with it is returned.
pub(crate) fn take(
    name: &str,
    mapping: &FieldMapping,
    id: &str,
    value: &Value,
) -> Result<Option<FieldMapping>> {
    let refuse = |why: String| Err(unreadable(name, mapping.kind, id, value, why));
    let given = match value {
        Value::Null => {
            return refuse(format!("[constant_keyword] field [{name}] doesn't accept [null] values"));
        }
        Value::Object(_) | Value::Array(_) => {
            return refuse(format!("Expected text but found {}", token(value)));
        }
        value => java_text(value),
    };
    match mapping.constant() {
        Some(known) if known == given => Ok(None),
        Some(_) => refuse(format!(
            "[constant_keyword] field [{name}] only accepts values that are equal to the value defined in the \
             mappings, but got [{given}]"
        )),
        None if given.len() > MOST_CONSTANT_BYTES => refuse(format!(
            "[constant_keyword] field [{name}] only accepts values of at most {MOST_CONSTANT_BYTES} bytes"
        )),
        None => Ok(Some(mapping.clone().with("value", given))),
    }
}

#[cfg(test)]
mod tests {
    use ruskdb_common::{IndexConfig, Mapping};
    use serde_json::json;

    use crate::DocMapper;

    #[test]
    fn the_mapping_has_the_value_and_the_schema_nothing() {
        let config = |properties: serde_json::Value| {
            let mapping = Mapping::from_request(&json!({ "properties": properties })).unwrap();
            IndexConfig { mapping, ..ruskdb_testkit::index_config("i", &[], None) }
        };
        let constant = json!({ "type": "constant_keyword" });
        let with = DocMapper::new(&config(json!({ "c": constant, "n": { "type": "long" } }))).unwrap();
        let without = DocMapper::new(&config(json!({ "n": { "type": "long" } }))).unwrap();
        assert_eq!(with.schema(), without.schema());

        let build = |c: serde_json::Value| {
            let document = json!({ "c": c, "n": 1 });
            with.build("1", &document.to_string(), &document)
        };
        assert_eq!(build(json!(["a", "a"])).unwrap().missing.properties["c"].constant(), Some("a"));
        for (value, why) in [
            (json!(["a", "b"]), "only accepts values that are equal"),
            (json!("x".repeat(40_000)), "at most 32766 bytes"),
        ] {
            let error = build(value).map(|_| ()).unwrap_err();
            assert!(format!("{error:?}").contains(why), "{error:?}");
        }
    }
}
