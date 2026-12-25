//! Fields with one value for all documents of an index. The mapping has it,
//! and nothing else does.

use serde_json::Value;

use crate::kind::mapping_error;
use crate::mapping::java_text;
use crate::{FieldMapping, Kind, Result};

/// Bytes such a value may have, which is as many as a keyword can.
pub const MOST_CONSTANT_BYTES: usize = 32_766;

impl FieldMapping {
    /// The value that all documents have in a `constant_keyword` field, unless
    /// none of them has told it yet.
    pub fn constant(&self) -> Option<&str> {
        self.text("value").filter(|_| self.kind == Kind::ConstantKeyword)
    }

    pub(crate) fn settle_constant(&mut self, path: &str) -> Result<()> {
        let Some(value) = self.options.get_mut("value") else { return Ok(()) };
        if !value.is_string() && !value.is_number() {
            return Err(mapping_error(format!(
                "Property [value] on field [{path}] must be a number or a string, but got [{}]",
                java_text(value)
            )));
        }
        let text = java_text(value);
        if text.len() > MOST_CONSTANT_BYTES {
            return Err(mapping_error(format!(
                "Property [value] on field [{path}] must not have more than {MOST_CONSTANT_BYTES} bytes"
            )));
        }
        *value = Value::String(text);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{Mapping, NewFields};

    fn parse(field: serde_json::Value) -> crate::Result<Mapping> {
        Mapping::from_request(&json!({ "properties": { "c": field } }))
    }

    #[test]
    fn a_value_is_a_text_and_stays() {
        let constant = |value: serde_json::Value| json!({ "type": "constant_keyword", "value": value });
        assert_eq!(parse(constant(json!(5))).unwrap().get("c").unwrap().constant(), Some("5"));
        for (field, why) in [
            (constant(json!(true)), "must be a number or a string, but got [true]"),
            (constant(json!(["a"])), "must be a number or a string, but got [[a]]"),
            (constant(json!(null)), "must not have a [null] value"),
            (constant(json!("x".repeat(40_000))), "must not have more than 32766 bytes"),
            (
                json!({ "type": "constant_keyword", "doc_values": false }),
                "unknown parameter [doc_values] on mapper [c] of type [constant_keyword]",
            ),
        ] {
            let error = parse(field).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }

        let mut known = parse(json!({ "type": "constant_keyword" })).unwrap();
        let told = parse(constant(json!("a"))).unwrap();
        let found = |of: &Mapping| NewFields { properties: of.properties.clone(), ..NewFields::default() };
        assert!(known.lacks(&found(&told)) && !known.differs(&found(&told)));
        known.merge(&told).unwrap();
        assert_eq!(known, told);
        let other = parse(constant(json!("b"))).unwrap();
        assert!(!known.lacks(&found(&other)) && known.differs(&found(&other)));
        for (new, to) in [(constant(json!("b")), "b"), (json!({ "type": "constant_keyword" }), "null")] {
            let error = known.merge(&parse(new).unwrap()).unwrap_err().to_string();
            assert!(
                error.contains(&format!("Cannot update parameter [value] from [a] to [{to}]")),
                "{error}"
            );
        }
    }
}
