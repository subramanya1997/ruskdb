//! Which objects of a mapping are looked at one by one, and which fields
//! each of them has.
//!
//! The objects at a `nested` path make up a level, as the documents
//! themselves do. A field belongs to the innermost level around it. With
//! `include_in_parent` and `include_in_root` the levels further out have its
//! values as well.

use std::borrow::Cow;
use std::collections::BTreeMap;

use crate::{Error, FieldMapping, Kind, Mapping, Problem, Result};

/// A place in the mapping whose objects are looked at one by one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedPath {
    pub path: String,
    /// The number of the level around it. `None` for that of the documents.
    pub above: Option<usize>,
    /// Whether that level has the values of these objects as well.
    pub in_above: bool,
    /// Whether the documents do, other than by way of the level around it.
    pub in_documents: bool,
}

type Fields = BTreeMap<String, FieldMapping>;

fn has_nested(fields: &Fields) -> bool {
    fields.values().any(|field| field.kind == Kind::Nested || has_nested(&field.properties))
}

/// What a level has of `fields`. `own` says whether they are its own or
/// included in it, and `is_root` whether it is that of the documents.
fn view(fields: &Fields, own: bool, is_root: bool) -> Fields {
    let mut seen = Fields::new();
    for (name, field) in fields {
        if !field.kind.is_object() {
            if own {
                seen.insert(name.clone(), field.clone());
            }
            continue;
        }
        let nested = field.kind == Kind::Nested;
        let own = match nested {
            true => {
                (own && field.flag("include_in_parent", false))
                    || (is_root && field.flag("include_in_root", false))
            }
            false => own,
        };
        let properties = view(&field.properties, own, is_root);
        // An object of the mapping is there without fields too.
        if own || !properties.is_empty() {
            let kind = if nested { Kind::Object } else { field.kind };
            let options = if nested { Default::default() } else { field.options.clone() };
            seen.insert(name.clone(), FieldMapping { kind, properties, fields: Fields::new(), options });
        }
    }
    seen
}

impl Mapping {
    /// Whether there is any level but that of the documents.
    pub fn has_nested(&self) -> bool {
        has_nested(&self.properties)
    }

    /// Every level but that of the documents, each after the one around it.
    pub fn nested(&self) -> Vec<NestedPath> {
        // `seen` says whether what the objects around have is in the documents.
        fn walk(fields: &Fields, path: &str, above: Option<usize>, seen: bool, out: &mut Vec<NestedPath>) {
            for (name, field) in fields.iter().filter(|(_, field)| field.kind.is_object()) {
                let path = if path.is_empty() { name.clone() } else { format!("{path}.{name}") };
                if field.kind != Kind::Nested {
                    walk(&field.properties, &path, above, seen, out);
                    continue;
                }
                let in_above = field.flag("include_in_parent", false);
                let in_documents = field.flag("include_in_root", false) && !(in_above && seen);
                out.push(NestedPath { path: path.clone(), above, in_above, in_documents });
                walk(&field.properties, &path, Some(out.len() - 1), (in_above && seen) || in_documents, out);
            }
        }
        let mut out = Vec::new();
        walk(&self.properties, "", None, true, &mut out);
        out
    }

    /// The mapping with only the fields that documents have, and not their
    /// objects.
    pub fn of_documents(&self) -> Cow<'_, Self> {
        if !self.has_nested() {
            return Cow::Borrowed(self);
        }
        Cow::Owned(Self { properties: view(&self.properties, true, true), options: self.options.clone() })
    }

    /// The mapping with only the fields that the objects at a nested `path`
    /// have, under their full names.
    pub fn of_objects(&self, path: &str) -> Self {
        let own = self.get(path).map(|object| view(&object.properties, true, false)).unwrap_or_default();
        let around = path.rsplit('.').fold(own, |properties, name| {
            Fields::from([(name.to_string(), FieldMapping { properties, ..FieldMapping::new(Kind::Object) })])
        });
        Self { properties: around, options: Default::default() }
    }

    /// Refuses more levels than the index is to have.
    pub(crate) fn check_nested(&self, most: u64) -> Result<()> {
        if self.nested().len() as u64 <= most {
            return Ok(());
        }
        let reason = format!("Limit of nested fields [{most}] has been exceeded");
        Err(Error::from(Problem::bad("mapper_parsing_exception", reason)))
    }

    /// Refuses values that would be copied to objects other than those they
    /// come from and those around these.
    pub fn check_copies(&self) -> Result<()> {
        if !self.has_nested() {
            return Ok(());
        }
        let levels = self.nested();
        let within = |level: &str, path: &str| {
            path.strip_prefix(level).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        };
        let level_of = |path: &str| {
            let around = levels.iter().filter(|level| within(&level.path, path));
            around.map(|level| level.path.as_str()).max_by_key(|level| level.len())
        };
        for leaf in self.leaves() {
            let from = level_of(&leaf.path);
            let targets = leaf.field.options.get("copy_to").and_then(serde_json::Value::as_array);
            for target in targets.into_iter().flatten().filter_map(serde_json::Value::as_str) {
                let to = level_of(target);
                if to.is_some_and(|to| !from.is_some_and(|from| within(to, from))) {
                    let reason = format!(
                        "Illegal combination of [copy_to] and [nested] mappings: [copy_to] may only copy data to \
                         the current nested document or any of its parents, however one [copy_to] directive is \
                         trying to copy data from nested object [{}] to [{}]",
                        from.unwrap_or("null"),
                        to.unwrap_or("null")
                    );
                    return Err(Problem::bad("illegal_argument_exception", reason).into());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn paths(mapping: &Mapping) -> Vec<String> {
        mapping.leaves().into_iter().map(|leaf| leaf.path).collect()
    }

    #[test]
    fn a_level_has_its_own_fields_and_those_included_in_it() {
        let long = || json!({ "type": "long" });
        let nested = |options: serde_json::Value, properties: serde_json::Value| {
            let mut field = json!({ "type": "nested", "properties": properties });
            field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
            field
        };
        let mapping = Mapping::from_request(&json!({ "properties": {
            "n": long(),
            "o": { "properties": {
                "a": nested(json!({ "include_in_parent": true }), json!({
                    "k": long(),
                    "x": nested(json!({ "include_in_parent": true }), json!({ "y": long() })),
                    "z": nested(json!({ "include_in_root": true }), json!({
                        "w": long(),
                        "v": nested(json!({ "include_in_parent": true }), json!({ "u": long() })),
                    })),
                })),
            } },
            "p": nested(json!({}), json!({ "q": long() })),
        } }))
        .unwrap();
        let levels = mapping.nested();
        let levels: Vec<_> = levels
            .iter()
            .map(|level| (level.path.as_str(), level.above, level.in_above, level.in_documents))
            .collect();
        assert_eq!(
            levels,
            [
                ("o.a", None, true, false),
                ("o.a.x", Some(0), true, false),
                ("o.a.z", Some(0), false, true),
                ("o.a.z.v", Some(2), true, false),
                ("p", None, false, false)
            ]
        );
        assert_eq!(paths(&mapping.of_documents()), ["n", "o.a.k", "o.a.x.y", "o.a.z.v.u", "o.a.z.w"]);
        assert_eq!(paths(&mapping.of_objects("o.a")), ["o.a.k", "o.a.x.y"]);
        assert_eq!(paths(&mapping.of_objects("o.a.z")), ["o.a.z.v.u", "o.a.z.w"]);
        assert_eq!(paths(&mapping.of_objects("p")), ["p.q"]);
        assert!(!mapping.of_documents().has_nested() && !mapping.of_objects("o.a").has_nested());
        assert!(mapping.check_nested(5).is_ok() && mapping.check_nested(4).is_err());
    }

    #[test]
    fn values_are_copied_outwards_only() {
        let mapping = |from: &str, inner: &str| {
            let field = |to: &str| json!({ "type": "keyword", "copy_to": to });
            Mapping::from_request(&json!({ "properties": {
                "all": { "type": "keyword" },
                "f": field(from),
                "a": { "type": "nested", "properties": {
                    "all": { "type": "keyword" },
                    "x": { "type": "nested", "properties": { "y": field(inner) } },
                } },
                "ab": { "type": "nested" },
            } }))
            .unwrap()
        };
        for (from, inner) in [("all", "all"), ("all", "a.all"), ("new", "a.x.other")] {
            assert!(mapping(from, inner).check_copies().is_ok(), "{from} {inner}");
        }
        for (from, inner) in [("a.all", "all"), ("all", "ab.all")] {
            assert!(mapping(from, inner).check_copies().is_err(), "{from} {inner}");
        }
    }
}
