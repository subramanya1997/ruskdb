//! The fields of a JSON object, their values as they were written.

use std::borrow::Cow;
use std::fmt;

use serde::de::{Deserialize, DeserializeSeed, Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;

/// The fields of an object by name. Reading one takes no more than finding
/// where its values end: neither they nor the names are copied.
#[derive(Debug, Default)]
pub struct Fields<'a>(Vec<(Cow<'a, str>, &'a RawValue)>);

impl<'a> Fields<'a> {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// In the order of their names.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &'a RawValue)> {
        self.0.iter().map(|(name, value)| (&**name, *value))
    }

    /// The value of the one with this name, and which one it is in that order.
    pub fn get(&self, name: &str) -> Option<(usize, &'a RawValue)> {
        let at = self.0.binary_search_by(|(known, _)| (**known).cmp(name)).ok()?;
        Some((at, self.0[at].1))
    }

    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
}

impl<'de: 'a, 'a> Deserialize<'de> for Fields<'a> {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Object;

        impl<'de> Visitor<'de> for Object {
            type Value = Fields<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Fields<'de>, A::Error> {
                let mut fields = Vec::with_capacity(32);
                while let Some(name) = map.next_key_seed(Name)? {
                    fields.push((name, map.next_value()?));
                }
                // Of several with a name the last one counts.
                if !fields.is_sorted_by(|(a, _), (b, _): &(Cow<'_, str>, _)| a < b) {
                    fields.reverse();
                    fields.sort_by(|(a, _), (b, _)| a.cmp(b));
                    fields.dedup_by(|(a, _), (b, _)| a == b);
                }
                Ok(Fields(fields))
            }
        }

        from.deserialize_map(Object)
    }
}

/// A name that is copied only if it is written with escapes.
struct Name;

impl<'de> DeserializeSeed<'de> for Name {
    type Value = Cow<'de, str>;

    fn deserialize<D: Deserializer<'de>>(self, from: D) -> Result<Self::Value, D::Error> {
        from.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for Name {
    type Value = Cow<'de, str>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a name")
    }

    fn visit_borrowed_str<E>(self, name: &'de str) -> Result<Self::Value, E> {
        Ok(name.into())
    }

    fn visit_str<E>(self, name: &str) -> Result<Self::Value, E> {
        Ok(name.to_owned().into())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn fields_are_those_of_a_map() {
        for raw in [
            "{}",
            r#"{"a":1,"b":[1, 2],"c":{"a":2}}"#,
            r#" { "b" : 1 , "a" : "x" } "#,
            r#"{"b":1,"a":2,"b":3,"a":4,"b":5}"#,
            r#"{"a":1,"a":2}"#,
            r#"{"\u0062":1,"a\n":2,"é":3,"":4,"b":5}"#,
        ] {
            let map: BTreeMap<String, &RawValue> = serde_json::from_str(raw).unwrap();
            let fields: Fields<'_> = serde_json::from_str(raw).unwrap();
            let all = |name: &str, value: &RawValue| (name.to_owned(), value.get().to_owned());
            let wanted: Vec<_> = map.iter().map(|(name, value)| all(name, value)).collect();
            assert_eq!(
                fields.iter().map(|(name, value)| all(name, value)).collect::<Vec<_>>(),
                wanted,
                "{raw}"
            );
            assert_eq!((fields.len(), fields.is_empty()), (map.len(), map.is_empty()));
            for (at, (name, value)) in map.iter().enumerate() {
                let found = fields.get(name).unwrap();
                assert_eq!((found.0, found.1.get()), (at, value.get()), "{raw}");
            }
            assert!(!fields.contains("zz"));
        }
        for raw in ["", "1", "[]", "null", r#"{"a"}"#, r#"{"a":}"#, r#"{"a":1"#] {
            assert!(serde_json::from_str::<Fields<'_>>(raw).is_err(), "{raw}");
        }
    }
}
