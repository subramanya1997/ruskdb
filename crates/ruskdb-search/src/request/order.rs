//! The order in which a search names things.
//!
//! An object in JSON has no order, and [`Value`] forgets it. Searches say
//! something with it all the same: aggregations that work on the buckets of
//! others run one after the other, and what is written first in a `sort` is
//! sorted by first. So the body of a search is read by [`read`], which notes
//! the order in such objects, in themselves, wherever it is not the order of
//! the alphabet. That way it is not lost on the way through scrolls and
//! caches either.

use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

/// Where the order is noted: for each member in turn, which one it is by the
/// alphabet. No aggregation can have this name.
const ORDER: &str = "[order]";

/// Reads the body of a search, or of something that has one in `source`.
pub fn read(text: &[u8]) -> serde_json::Result<Value> {
    read_as(Place::Body, text)
}

/// Reads a request with a search template in it. One that is written as an
/// object becomes the text of that object.
pub fn read_template(text: &[u8]) -> serde_json::Result<Value> {
    read_as(Place::Template, text)
}

fn read_as(place: Place, text: &[u8]) -> serde_json::Result<Value> {
    let mut json = serde_json::Deserializer::from_slice(text);
    let value = place.deserialize(&mut json)?;
    json.end()?;
    Ok(value)
}

/// The members of an object as they were written, if that has been noted.
pub(crate) fn members(object: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let noted = object.get(ORDER).and_then(Value::as_array);
    let Some(noted) = noted.filter(|noted| noted.len() + 1 == object.len()) else {
        return object.iter().collect();
    };
    let mut all: Vec<Option<_>> = object.iter().filter(|(name, _)| *name != ORDER).map(Some).collect();
    let mut take = |at: &Value| all.get_mut(usize::try_from(at.as_u64()?).ok()?)?.take();
    let ordered: Option<Vec<_>> = noted.iter().map(&mut take).collect();
    // Whoever wrote that name in a request gets to hear that it is wrong.
    ordered.unwrap_or_else(|| object.iter().collect())
}

/// What a value is part of, as far as it matters for finding the objects that
/// have an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// All of a search.
    Body,
    Template,
    /// Searches whose ranking is judged.
    Rated,
    /// Its `query`, in which there may be `inner_hits` anywhere.
    Query,
    Collapse,
    InnerHits,
    /// Aggregations by name.
    Aggregations,
    Aggregation,
    Options,
    /// `sort`, or `order` of buckets.
    Sort,
    Elsewhere,
}

impl Place {
    fn has_order(self) -> bool {
        matches!(self, Self::Aggregations | Self::Sort)
    }

    fn member(self, name: &str) -> Self {
        match (self, name) {
            (Self::Body | Self::Aggregation, "aggs" | "aggregations") => Self::Aggregations,
            (Self::Body | Self::InnerHits, "sort") | (Self::Options, "sort" | "order") => Self::Sort,
            (Self::Body | Self::InnerHits, "collapse") => Self::Collapse,
            (Self::Body, "query" | "post_filter") => Self::Query,
            // Of a search whose documents are copied.
            (Self::Body, "source") => Self::Body,
            (Self::Body, "requests") => Self::Rated,
            (Self::Rated, "request") => Self::Body,
            (Self::Query | Self::Collapse, "inner_hits") => Self::InnerHits,
            (Self::Query, _) => Self::Query,
            (Self::Aggregations, _) => Self::Aggregation,
            (Self::Aggregation, name) if name != "meta" => Self::Options,
            _ => Self::Elsewhere,
        }
    }

    fn element(self) -> Self {
        match self {
            Self::Sort | Self::Query | Self::InnerHits | Self::Rated => self,
            _ => Self::Elsewhere,
        }
    }
}

impl<'de> DeserializeSeed<'de> for Place {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, json: D) -> Result<Value, D::Error> {
        match self {
            Self::Elsewhere => serde::Deserialize::deserialize(json),
            _ => json.deserialize_any(self),
        }
    }
}

impl<'de> Visitor<'de> for Place {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut json: A) -> Result<Value, A::Error> {
        let mut elements = Vec::new();
        while let Some(element) = json.next_element_seed(self.element())? {
            elements.push(element);
        }
        Ok(Value::Array(elements))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut json: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        let mut names = Vec::new();
        while let Some(name) = json.next_key::<String>()? {
            let value = match (self, name.as_str()) {
                (Self::Template, "source") => template(&json.next_value::<Box<RawValue>>()?)?,
                _ => json.next_value_seed(self.member(&name))?,
            };
            if self.has_order() {
                if object.contains_key(&name) {
                    return Err(A::Error::custom(format!("Duplicate field '{name}'")));
                }
                names.push(name.clone());
            }
            object.insert(name, value);
        }
        if !names.is_sorted() && !object.contains_key(ORDER) {
            let mut sorted: Vec<&String> = names.iter().collect();
            sorted.sort_unstable();
            let place = |name: &String| sorted.partition_point(|other| *other < name);
            let order = names.iter().map(place).collect::<Vec<_>>();
            object.insert(ORDER.into(), order.into());
        }
        Ok(Value::Object(object))
    }
}

fn template<E: Error>(source: &RawValue) -> Result<Value, E> {
    match source.get().starts_with('{') {
        true => Ok(source.get().into()),
        false => serde_json::from_str(source.get()).map_err(E::custom),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn names(object: &Value) -> Vec<&str> {
        members(object.as_object().unwrap()).into_iter().map(|(name, _)| name.as_str()).collect()
    }

    #[test]
    fn what_has_an_order_keeps_it() {
        let text = r#"{
            "query": { "nested": { "z": 1, "a": 2, "inner_hits": { "sort": { "q": 1, "p": 2 } } } },
            "sort": [{ "z": "asc", "b": "desc" }, "c"],
            "collapse": { "inner_hits": [{ "sort": { "y": 1, "x": 2 } }] },
            "aggs": {
                "z": { "terms": { "order": { "_key": "asc", "_count": "asc" } }, "aggregations": {
                    "n": { "bucket_sort": { "sort": { "m": "asc", "c": "asc" } } }, "b": {}, "h": {}
                } },
                "a": { "filter": { "z": { "b": 1, "a": [1.5, -2, null, true] } }, "meta": { "z": 1, "a": 2 } }
            }
        }"#;
        let body = read(text.as_bytes()).unwrap();
        let of = |path: &str| names(body.pointer(path).unwrap());
        assert_eq!(of("/query/nested/inner_hits/sort"), ["q", "p"]);
        assert_eq!(of("/sort/0"), ["z", "b"]);
        assert_eq!(of("/collapse/inner_hits/0/sort"), ["y", "x"]);
        assert_eq!(of("/aggs"), ["z", "a"]);
        assert_eq!(of("/aggs/z/terms/order"), ["_key", "_count"]);
        assert_eq!(of("/aggs/z/aggregations"), ["n", "b", "h"]);
        assert_eq!(of("/aggs/z/aggregations/n/bucket_sort/sort"), ["m", "c"]);

        let rated = read(br#"{"requests":[{"request":{"sort":{"b":1,"a":2}}}]}"#).unwrap();
        assert_eq!(names(&rated["requests"][0]["request"]["sort"]), ["b", "a"]);

        // Nothing else is touched, and the order survives being written.
        let plain: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["aggs"]["a"], plain["aggs"]["a"]);
        assert_eq!(body["query"]["nested"]["a"], 2);
        let again: Value = serde_json::from_str(&body.to_string()).unwrap();
        assert_eq!(names(&again["aggs"]["z"]["aggregations"]), ["n", "b", "h"]);
        let sorted = r#"{"aggs":{"a":{"max":{"field":"x"}},"b":{}},"sort":{"a":1},"size":3}"#;
        assert_eq!(read(sorted.as_bytes()).unwrap(), serde_json::from_str::<Value>(sorted).unwrap());
    }

    #[test]
    fn whoever_makes_up_an_order_is_not_believed() {
        for order in [json!([0]), json!([0, 0]), json!([0, 2]), json!([1, -1]), json!({ "a": 1 }), json!(1)] {
            let object = json!({ "b": 1, "a": 2, "[order]": order });
            assert_eq!(names(&object), ["[order]", "a", "b"]);
        }
        for wrong in ["{", "{} {}", r#"{"aggs":{"a":{},"a":{}}}"#, "[1,", ""] {
            assert!(read(wrong.as_bytes()).is_err(), "{wrong}");
        }
        assert!(read(format!("{}1", r#"{"query":"#.repeat(100_000)).as_bytes()).is_err());
    }

    #[test]
    fn templates_become_text() {
        let text = r#"{"source": {"sort": {"b": 1, "a": "{{x}}"}}, "params": {"x": 1}}"#;
        let request = read_template(text.as_bytes()).unwrap();
        assert_eq!(request, json!({ "source": r#"{"sort": {"b": 1, "a": "{{x}}"}}"#, "params": { "x": 1 } }));
        let request = read_template(br#"{"source": "{\"a\": 1}", "id": null}"#).unwrap();
        assert_eq!(request, json!({ "source": "{\"a\": 1}", "id": null }));
    }
}
