//! Fields that take whole objects. Every value in one is a word of the field
//! itself, and once more, with its key before it, of a second field that only
//! this crate knows by name.

use std::borrow::Cow;

use ruskdb_common::{FieldMapping, Kind, Result, glob};
use serde_json::{Map, Value};

use crate::document::Node;
use crate::mapper::{DocMapper, MappedField};

/// Stands between a key and its value, and so cannot be in a key.
pub(crate) const KEY_END: char = '\0';

/// Comes right after [`KEY_END`]: all values of a key are before it.
const AFTER_KEY: char = '\u{1}';

/// Objects within objects, unless a field has a limit of its own.
const DEPTH_LIMIT: usize = 20;

/// Bytes of the values of a document together with their keys. A long key
/// is there again for each of its values.
pub(crate) const MOST_WITH_KEYS: usize = 64 << 20;

/// What is particular about a flattened field.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Flat {
    pub depth_limit: usize,
    /// Whether a synthetic source has the values of a list in their order.
    pub keeps_order: bool,
}

impl Flat {
    pub fn of(mapping: &FieldMapping) -> Option<Self> {
        let limit = mapping.options.get("depth_limit").and_then(Value::as_u64);
        (mapping.kind == Kind::Flattened).then(|| Self {
            depth_limit: limit.map_or(DEPTH_LIMIT, |limit| limit as usize),
            keeps_order: mapping.text("preserve_leaf_arrays") == Some("exact"),
        })
    }
}

/// The field with the values of the flattened field `name` and their keys.
/// No other can be called so, as none has an empty part in its name.
pub(crate) fn with_keys(name: &str) -> String {
    format!("{name}..keyed")
}

/// The flattened field whose values and keys are in the field `name`, or
/// else that name.
pub fn without_keys(name: &str) -> &str {
    name.strip_suffix("..keyed").unwrap_or(name)
}

/// The values that a flattened field has under one of its keys.
#[derive(Clone, Copy)]
pub struct Keyed<'a> {
    /// What holds them, together with those of all other keys.
    pub field: &'a MappedField,
    pub key: &'a str,
}

impl Keyed<'_> {
    /// A value of the key as it is indexed. The beginning of one makes the
    /// beginning of the other.
    pub fn word(&self, value: &str) -> String {
        format!("{}{KEY_END}{value}", self.key)
    }

    /// The name to open their column by, see [`column_and_key`].
    pub fn column(&self) -> String {
        format!("{}{KEY_END}{}", self.field.stored_as, self.key)
    }

    /// The name of the flattened field.
    fn holder(&self) -> &str {
        without_keys(&self.field.stored_as)
    }

    /// Where documents have the values.
    pub fn whole_name(&self) -> String {
        format!("{}.{}", self.holder(), self.key)
    }
}

/// All values of a key, as they are indexed, are from the first of these on
/// and before the second. Each begins with the first.
pub fn value_range(key: &str) -> (String, String) {
    (format!("{key}{KEY_END}"), format!("{key}{AFTER_KEY}"))
}

/// The column that the name of one stands for, and the key if only the
/// values of that are meant.
pub fn column_and_key(name: &str) -> (&str, Option<&str>) {
    match name.split_once(KEY_END) {
        Some((column, key)) => (column, Some(key)),
        None => (name, None),
    }
}

/// What there is under a key.
#[derive(Clone, Copy)]
pub(crate) enum Found<'n> {
    /// A value that is no list and no object.
    Value,
    /// What is there for a key with a field of its own, except for objects:
    /// their values have further keys.
    Mapped(&'n Node),
    /// An object within more of them than there may be.
    TooDeep,
}

impl Found<'_> {
    /// Why the flattened field `name` cannot have this.
    pub fn refused(self, name: &str, flat: Flat, key: &str) -> Option<String> {
        let limit = flat.depth_limit;
        match self {
            Self::TooDeep => Some(format!(
                "The provided [flattened] field [{name}] exceeds the maximum depth limit of [{limit}]."
            )),
            Self::Value if key.contains(KEY_END) => Some(format!(
                "Keys in [flattened] fields cannot contain the reserved character \\0. Offending key: [{key}]."
            )),
            _ => None,
        }
    }
}

type Visit<'n, 'v, 'f> = dyn FnMut(&str, Found<'n>, &'v Value) -> Result<()> + 'f;

/// Goes through the values in an object with their full keys.
struct Walk<'n, 'v, 'f> {
    key: String,
    /// Whether a name led here that goes on after that of the field.
    named: bool,
    depth_limit: usize,
    visit: &'f mut Visit<'n, 'v, 'f>,
}

/// Calls `visit` for each value in an object, those of lists one by one. The
/// keys that have fields of their own are below `node`. `before` is where in
/// the field the object is. Only that can be the name of a field that is no
/// key of this one, but has a name that begins with its name.
pub(crate) fn each_value<'n, 'v>(
    node: Option<&'n Node>,
    before: Option<&str>,
    value: &'v Value,
    depth_limit: usize,
    visit: &mut Visit<'n, 'v, '_>,
) -> Result<()> {
    // Lifetimes of the walk are those of this call.
    fn run<'n, 'v, 'f>(
        walk: &mut Walk<'n, 'v, 'f>,
        node: Option<&'n Node>,
        before: Option<&str>,
        value: &'v Value,
    ) -> Result<()> {
        match (before, value) {
            (Some(key), value) => walk.field(node, key, value, 1),
            (None, Value::Object(object)) => walk.fields(node, object, 1),
            _ => Ok(()),
        }
    }
    run(&mut Walk { key: String::new(), named: before.is_some(), depth_limit, visit }, node, before, value)
}

impl<'n, 'v> Walk<'n, 'v, '_> {
    fn fields(&mut self, node: Option<&'n Node>, object: &'v Map<String, Value>, depth: usize) -> Result<()> {
        object.iter().try_for_each(|(key, value)| self.field(node, key, value, depth))
    }

    fn field(&mut self, node: Option<&'n Node>, key: &str, value: &'v Value, depth: usize) -> Result<()> {
        let around = self.key.len();
        if depth > 1 {
            self.key.push('.');
        }
        self.key.push_str(key);
        let done = self.value(node.and_then(|node| node.find(key)), value, depth);
        self.key.truncate(around);
        done
    }

    fn value(&mut self, node: Option<&'n Node>, value: &'v Value, depth: usize) -> Result<()> {
        let is_field = |node: &Node| node.leaf && (node.keyed || self.named && depth == 1);
        match (node, value) {
            (Some(node), Value::Array(items)) if is_field(node) && has_objects(items) => {
                self.apart(node, items, depth)
            }
            (Some(node), value) if is_field(node) && !value.is_object() => {
                (self.visit)(&self.key, Found::Mapped(node), value)
            }
            (_, Value::Array(items)) => items.iter().try_for_each(|item| self.value(node, item, depth)),
            (_, Value::Object(object)) if depth < self.depth_limit => self.fields(node, object, depth + 1),
            (_, Value::Object(_)) if depth >= self.depth_limit => {
                (self.visit)(&self.key, Found::TooDeep, value)
            }
            (_, value) => (self.visit)(&self.key, Found::Value, value),
        }
    }

    /// The items of a list for a key with a field of its own, one by one.
    fn apart(&mut self, node: &'n Node, items: &'v [Value], depth: usize) -> Result<()> {
        items.iter().try_for_each(|item| match item {
            Value::Array(items) => self.apart(node, items, depth),
            item => self.value(Some(node), item, depth),
        })
    }
}

/// Whether there are objects in a list or in the lists in it.
fn has_objects(items: &[Value]) -> bool {
    items.iter().any(|item| match item {
        Value::Array(items) => has_objects(items),
        item => item.is_object(),
    })
}

impl DocMapper {
    /// The values under a key of a flattened field, if `name` stands for
    /// that and not for a field.
    pub fn keyed<'a>(&'a self, name: &'a str) -> Option<Keyed<'a>> {
        if self.with_keys.is_empty() || self.mapped(name).is_some() || name.contains(KEY_END) {
            return None;
        }
        let own = self.given_name(name);
        own.match_indices('.').find_map(|(at, _)| {
            let before = &own[..at];
            // A runtime field of the name has no keys.
            if own == name && self.is_hidden(before) {
                return None;
            }
            let field = self.with_keys.get(self.given_name(before))?;
            Some(Keyed { field, key: &own[at + 1..] })
        })
    }

    /// The whole name of a field, or of a key of a flattened one, that goes
    /// by `name`, unless that is the name of a runtime field.
    pub fn whole_name<'a>(&'a self, name: &'a str) -> Cow<'a, str> {
        if self.others.is_empty() {
            return name.into();
        }
        let Some(keyed) = self.keyed(name) else { return self.own_name(name).into() };
        let whole = keyed.whole_name();
        if self.is_hidden(keyed.holder()) || self.is_hidden(&whole) { name.into() } else { whole.into() }
    }

    /// What holds the values of `name`, be it a field or a key of a flattened
    /// one, and the name to open its column by.
    pub fn holder<'a>(&'a self, name: &'a str) -> Option<(&'a MappedField, Cow<'a, str>)> {
        let mapped = self.mapped(name).or_else(|| self.series_column(name));
        let mapped = mapped.map(|field| (field, Cow::Borrowed(field.name.as_str())));
        mapped.or_else(|| self.keyed(name).map(|keyed| (keyed.field, Cow::Owned(keyed.column()))))
    }

    /// The same for each field that a name with `*` in it stands for, by its
    /// name. Keys are not known here, so they have to be named.
    pub fn holders<'a>(
        &'a self,
        pattern: &'a str,
    ) -> impl Iterator<Item = (&'a MappedField, &'a str, Cow<'a, str>)> {
        let keyed = self.keyed(pattern).map(|keyed| (keyed.field, pattern, keyed.column().into()));
        let mapped = self.matching(pattern).chain(self.series_column(pattern));
        let mapped = mapped.map(|field| (field, field.name.as_str()));
        let others = self.other_names().filter(move |(name, _)| glob(pattern, name));
        let others = others.filter_map(|(name, _)| Some((self.mapped(name)?, name)));
        mapped.chain(others).map(|(field, name)| (field, name, field.name.as_str().into())).chain(keyed)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn read(value: &Value, depth_limit: usize) -> (Vec<String>, Vec<String>) {
        let flat = Flat { depth_limit, keeps_order: false };
        let (mut taken, mut refused) = (Vec::new(), Vec::new());
        each_value(None, None, value, depth_limit, &mut |key, found, value| {
            match found.refused("f", flat, key) {
                Some(why) => refused.push(why),
                None => taken.push(format!("{key}={value}")),
            }
            Ok(())
        })
        .unwrap();
        (taken, refused)
    }

    #[test]
    fn values_come_with_their_full_keys() {
        let given = json!({ "a": { "b": [1, { "c.d": [[2]] }] }, "": { "x": true, "": null }, "e..f": "g" });
        let (taken, refused) = read(&given, 20);
        assert_eq!(taken, [".=null", ".x=true", "a.b=1", "a.b.c.d=2", "e..f=\"g\""]);
        assert!(refused.is_empty());
    }

    #[test]
    fn what_no_field_can_hold_is_refused() {
        // The depth is that of objects, however long the key.
        assert_eq!(read(&json!({ "a": { "b": { "c": 1 } }, "a.b.c.d.e": 1 }), 3).0.len(), 2);
        let (taken, refused) = read(&json!({ "a": { "b": { "c": [{ "d": 1 }] } } }), 3);
        assert!(taken.is_empty());
        assert!(refused[0].ends_with("[f] exceeds the maximum depth limit of [3]."), "{refused:?}");
        let refused = read(&json!({ "a": [{ "b\0": 1 }] }), 3).1;
        assert!(refused[0].ends_with("Offending key: [a.b\0]."), "{refused:?}");
    }
}
