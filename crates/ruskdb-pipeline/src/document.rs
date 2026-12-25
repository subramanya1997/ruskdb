//! A document on its way through a pipeline: what it says, where it goes and
//! what is known about the run.

use crate::error::{Result, class_cast, illegal, not_a_number};
use crate::path::{Access, Path};
use crate::value::{DEEP, Map, Value, write_members};

/// Bytes that a document may take while processors work on it.
pub const LARGEST: usize = 100 << 20;

/// Keys that say where a document goes instead of being part of it.
pub const METADATA: [&str; 9] = [
    "_index",
    "_id",
    "_routing",
    "_version",
    "_version_type",
    "_if_seq_no",
    "_if_primary_term",
    "_dynamic_templates",
    "_type",
];

const VERSION_TYPES: [&str; 3] = ["internal", "external", "external_gte"];

#[derive(Debug, Clone, Default)]
pub struct Document {
    meta: Map,
    source: Map,
    /// `_ingest`: what is known about the run.
    pub ingest: Map,
    pub access: Access,
    /// Bytes it takes, roughly.
    size: usize,
    /// Changes with every change of `meta` and `source`.
    changes: u64,
    /// Whether a processor sent it to another index, whose own pipelines are
    /// to run next.
    pub rerouted: bool,
    /// Whether nothing more of the pipeline is to run.
    pub terminated: bool,
}

/// What holds the value at the end of a path.
enum Holder<'a> {
    Map(&'a mut Map),
    List(&'a mut Vec<Value>, usize),
    /// The document itself, for a key of `meta`.
    Meta(&'a mut Map),
}

/// What every document has, so that it cannot be part of one as well.
const ALWAYS: [&str; 4] = ["_index", "_id", "_version", "_version_type"];

fn is_meta(key: &str) -> bool {
    METADATA.contains(&key)
}

/// Fails if the source has members that are metadata of every document.
pub fn check_source(source: &Map) -> Result<()> {
    let odd = ALWAYS.iter().filter_map(|key| Some(format!("{key}:{}", source.get(*key)?.show())));
    let mut odd: Vec<String> = odd.collect();
    odd.sort();
    match odd.is_empty() {
        true => Ok(()),
        false => Err(illegal(format!("unexpected metadata [{}] in source", odd.join(", ")))),
    }
}

/// Fails if the source has a member that is about to become metadata too.
fn check_free(source: &Map, key: &str) -> Result<()> {
    match source.get(key) {
        Some(value) => Err(illegal(format!("unexpected metadata [{key}:{}] in source", value.show()))),
        None => Ok(()),
    }
}

impl Document {
    /// Fails if the source has members that are metadata of every document.
    /// Others that are called like metadata stay where they are, and no
    /// processor sees them.
    pub fn new(index: &str, id: Option<&str>, source: Map) -> Result<Document> {
        check_source(&source)?;
        let mut meta = Map::new();
        meta.insert("_index".into(), index.into());
        // Null for one that is yet to get one.
        meta.insert("_id".into(), id.map_or(Value::Null, Value::from));
        let size = source.values().map(Value::weight).sum();
        Ok(Document { meta, source, size, ..Document::default() })
    }

    pub fn source(&self) -> &Map {
        &self.source
    }

    pub fn meta(&self) -> &Map {
        &self.meta
    }

    pub fn into_source(self) -> Map {
        self.source
    }

    pub fn meta_text(&self, key: &str) -> Option<&str> {
        self.meta.get(key).and_then(Value::as_str)
    }

    pub fn meta_number(&self, key: &str) -> Option<i64> {
        self.meta.get(key).and_then(Value::as_i64)
    }

    /// Bytes it takes, roughly.
    pub fn size(&self) -> usize {
        self.size
    }

    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// Sets metadata.
    pub fn set_meta(&mut self, key: &str, value: Value) -> Result<()> {
        check_meta(key, &value)?;
        check_free(&self.source, key)?;
        self.changes += 1;
        self.meta.insert(key.to_string(), value);
        Ok(())
    }

    /// Whether no more of the pipeline at work is to run.
    pub fn is_done(&self) -> bool {
        self.rerouted || self.terminated
    }

    /// Sends it to another index. No more of the pipelines at work is to run.
    pub fn reroute(&mut self, index: &str) -> Result<()> {
        self.rerouted = true;
        self.set_meta("_index", index.into())
    }

    /// Everything a script or a template sees at the top, as JSON.
    pub fn whole(&self) -> String {
        let mut out = String::with_capacity(self.size / 2 + 128);
        out.push('{');
        write_members(self.source.iter().filter(|(key, _)| !is_meta(key)), &mut out);
        write_members(&self.meta, &mut out);
        out.push('}');
        out
    }

    /// Takes over what a script made of [`Self::whole`].
    pub fn replace(&mut self, whole: Map) -> Result<()> {
        self.meta.clear();
        self.source.retain(|key, _| is_meta(key));
        self.size = self.source.values().map(Value::weight).sum();
        self.changes += 1;
        for (key, value) in whole {
            if is_meta(&key) {
                self.set_meta(&key, value)?;
            } else {
                self.grow(&value, 0)?;
                self.source.insert(key, value);
            }
        }
        Ok(())
    }

    /// Makes something else of the document itself.
    pub fn rewrite(&mut self, change: impl FnOnce(Map) -> Map) -> Result<()> {
        let source = change(std::mem::take(&mut self.source));
        (self.size, self.changes) = (0, self.changes + 1);
        let fits = source.values().try_for_each(|value| self.grow(value, 0));
        self.source = source;
        fits
    }

    fn top(&self, path: &Path, key: &str) -> Option<&Value> {
        match path.ingest {
            true => self.ingest.get(key),
            false if is_meta(key) => self.meta.get(key),
            false => self.source.get(key),
        }
    }

    /// The value at a path, or why there is none.
    pub fn get(&self, path: &Path) -> Result<&Value> {
        let missing = |at| {
            let part = path.missing(at, self.access);
            illegal(format!("field [{part}] not present as part of path [{}]", path.text))
        };
        let first = path.next_key(0, self.access, |key| self.top(path, key).is_some());
        let (key, mut next) = first.ok_or_else(|| missing(0))?;
        let mut here = self.top(path, key).ok_or_else(|| missing(0))?;
        while next < path.len() {
            here = match here {
                Value::Map(map) => {
                    let found = path.next_key(next, self.access, |key| map.contains_key(key));
                    let (key, then) = found.ok_or_else(|| missing(next))?;
                    next = then;
                    &map[key]
                }
                Value::List(items) => {
                    let at = position(path, next, self.access, items.len()).map_err(Position::plain)?;
                    next += 1;
                    &items[at]
                }
                other => return Err(dead_end("resolve", path, next, other)),
            };
        }
        Ok(here)
    }

    /// The value at a path, or none if it is missing or null.
    pub fn find(&self, path: &Path) -> Option<&Value> {
        self.get(path).ok().filter(|value| !value.is_null())
    }

    pub fn has(&self, path: &Path) -> bool {
        self.get(path).is_ok()
    }

    /// The same, but a position that a list does not have is an error.
    pub fn has_in_range(&self, path: &Path) -> Result<bool> {
        match self.get(path) {
            Ok(_) => Ok(true),
            Err(why) if why.reason.contains("is out of bounds for array") => Err(why),
            Err(_) => Ok(false),
        }
    }

    /// The text at a path. Null counts as nothing if that is allowed.
    pub fn text(&self, path: &Path, ignore_missing: bool) -> Result<Option<&str>> {
        match self.get(path) {
            Ok(Value::Str(text)) => Ok(Some(text)),
            Ok(Value::Null) if ignore_missing => Ok(None),
            Ok(Value::Null) => Err(illegal(format!("field [{}] is null, cannot process it.", path.text))),
            Ok(other) => Err(not_castable(path, other, "java.lang.String")),
            Err(_) if ignore_missing => Ok(None),
            Err(why) => Err(why),
        }
    }

    /// Goes to what holds the end of the path, making objects on the way if
    /// that is wanted.
    fn holder<'a>(&'a mut self, path: &'a Path, verb: &str) -> Result<(Holder<'a>, &'a str)> {
        let create = verb == "set";
        // Whether it is in the source, but called like metadata.
        let mut hides = false;
        let access = self.access;
        let mut from = 0;
        let mut map = if path.ingest {
            &mut self.ingest
        } else {
            let leads_there = |key: &str| is_meta(key) && (create || self.meta.contains_key(key));
            match path.next_key(0, access, leads_there) {
                Some((key, next)) if next == path.len() => {
                    if create {
                        check_free(&self.source, key)?;
                    }
                    return Ok((Holder::Meta(&mut self.meta), key));
                }
                Some(_) => &mut self.meta,
                None => {
                    hides = true;
                    &mut self.source
                }
            }
        };
        loop {
            // In an object.
            let hidden = std::mem::take(&mut hides);
            let is_there = |key: &str| map.contains_key(key) && !(hidden && is_meta(key));
            let key = match path.next_key(from, access, is_there) {
                Some((key, next)) if next == path.len() => return Ok((Holder::Map(map), key)),
                Some((key, next)) => {
                    from = next;
                    key
                }
                None if create && (access == Access::Flexible || from + 1 == path.len()) => {
                    return Ok((Holder::Map(map), path.rest(from)));
                }
                None if create => {
                    let key = path.part(from);
                    map.insert(key.to_string(), Value::Map(Map::new()));
                    from += 1;
                    key
                }
                None => {
                    let part = path.missing(from, access);
                    return Err(illegal(format!(
                        "field [{part}] not present as part of path [{}]",
                        path.text
                    )));
                }
            };
            let mut here = &mut map[key];
            // In a list, or lists in lists.
            while let Value::List(items) = here {
                let at = position(path, from, access, items.len());
                let at = at.map_err(|why| if create { why.explained() } else { why.plain() })?;
                if from + 1 == path.len() {
                    return Ok((Holder::List(items, at), path.part(from)));
                }
                here = &mut items[at];
                from += 1;
            }
            match here {
                Value::Map(next) => map = next,
                other if from + 1 == path.len() => return Err(dead_end(verb, path, from, other)),
                other => return Err(dead_end("resolve", path, from, other)),
            }
        }
    }

    /// Accounts for a value that is to stand below so many others.
    fn grow(&mut self, value: &Value, below: usize) -> Result<()> {
        let size = self.size + value.weight();
        if size > LARGEST {
            return Err(illegal(format!("the document would take more than {} MB", LARGEST >> 20)));
        }
        if below + value.depth() >= DEEP {
            return Err(illegal(format!("the document would be nested deeper than {DEEP} levels")));
        }
        self.size = size;
        Ok(())
    }

    pub fn set(&mut self, path: &Path, value: impl Into<Value>) -> Result<()> {
        let value = value.into();
        self.changes += 1;
        let before = self.size;
        self.grow(&value, path.len())?;
        let old = self.holder(path, "set").and_then(|(holder, key)| match holder {
            Holder::Meta(meta) => {
                check_meta(key, &value)?;
                Ok(meta.insert(key.to_string(), value))
            }
            Holder::Map(map) => Ok(map.insert(key.to_string(), value)),
            Holder::List(items, at) => Ok(Some(std::mem::replace(&mut items[at], value))),
        });
        match old {
            Ok(old) => self.size = self.size.saturating_sub(old.map_or(0, |old| old.weight())),
            Err(why) => {
                self.size = before;
                return Err(why);
            }
        }
        Ok(())
    }

    /// Takes a value out.
    pub fn remove(&mut self, path: &Path) -> Result<Value> {
        self.changes += 1;
        let (holder, key) = self.holder(path, "remove")?;
        let old = match holder {
            Holder::Meta(_) if key == "_version" => return Err(illegal("_version cannot be removed")),
            Holder::Meta(map) | Holder::Map(map) => map.shift_remove(key).unwrap_or_default(),
            Holder::List(items, at) => items.remove(at),
        };
        self.size = self.size.saturating_sub(old.weight());
        Ok(old)
    }

    /// The members of the object at a path, or of the document itself.
    pub fn members(&self, path: Option<&Path>) -> Result<&Map> {
        match path.map(|path| self.get(path)).transpose()? {
            None => Ok(&self.source),
            Some(Value::Map(map)) => Ok(map),
            Some(other) => Err(class_cast(other.class(), "java.util.Map")),
        }
    }

    /// Takes a member out by its key, whatever dots that has.
    pub fn take_member(&mut self, path: Option<&Path>, key: &str) -> Result<Value> {
        self.changes += 1;
        let holder = path.map(|path| self.holder(path, "remove")).transpose()?;
        let members = match holder {
            None => &mut self.source,
            Some((Holder::Map(map) | Holder::Meta(map), key)) => match &mut map[key] {
                Value::Map(map) => map,
                other => return Err(class_cast(other.class(), "java.util.Map")),
            },
            Some((Holder::List(items, at), _)) => match &mut items[at] {
                Value::Map(map) => map,
                other => return Err(class_cast(other.class(), "java.util.Map")),
            },
        };
        let value = members.shift_remove(key).unwrap_or_default();
        self.size = self.size.saturating_sub(value.weight());
        Ok(value)
    }

    /// Adds values to the list at a path, or makes a list of what is there.
    pub fn append(&mut self, path: &Path, more: Vec<Value>, allow_duplicates: bool) -> Result<()> {
        self.changes += 1;
        let mut items = match self.has(path) {
            true => {
                let (holder, key) = self.holder(path, "remove")?;
                let there = match holder {
                    Holder::Meta(map) => map[key].clone(),
                    Holder::Map(map) => std::mem::take(&mut map[key]),
                    Holder::List(items, at) => std::mem::take(&mut items[at]),
                };
                self.size = self.size.saturating_sub(there.weight());
                match there {
                    Value::List(items) => items,
                    // What is there already stays as it is, if it would not
                    // become more.
                    one if !allow_duplicates && more.iter().all(|value| *value == one) => {
                        return self.set(path, one);
                    }
                    one => vec![one],
                }
            }
            false => Vec::new(),
        };
        if allow_duplicates {
            items.extend(more);
        } else {
            let mut seen: std::collections::HashSet<String> = items.iter().map(Value::to_json).collect();
            items.extend(more.into_iter().filter(|value| seen.insert(value.to_json())));
        }
        self.set(path, Value::List(items))
    }

    /// Adds members to the document itself.
    pub fn add(&mut self, members: Map, merge: bool) -> Result<()> {
        for (key, value) in members {
            self.changes += 1;
            self.grow(&value, 1)?;
            match self.source.get_mut(&key) {
                Some(Value::Map(there)) if merge && matches!(value, Value::Map(_)) => {
                    if let Value::Map(new) = value {
                        merge_into(there, new);
                    }
                }
                _ if is_meta(&key) => self.set_meta(&key, value)?,
                _ => {
                    self.source.insert(key, value);
                }
            }
        }
        Ok(())
    }

    /// Takes away the fields that have nothing to do with these names: that
    /// are not one of them, nor in one of them, nor have one of them in
    /// them. What no path leads to stays, whatever it is called.
    pub fn keep(&mut self, names: &[String]) {
        self.changes += 1;
        let kept: Vec<&str> = names.iter().map(String::as_str).chain(METADATA).collect();
        keep_in(&mut self.source, &kept, self.access);
        self.size = self.source.values().map(Value::weight).sum();
    }
}

pub(crate) fn merge_into(there: &mut Map, new: Map) {
    for (key, value) in new {
        match (there.get_mut(&key), value) {
            (Some(Value::Map(there)), Value::Map(new)) => merge_into(there, new),
            (_, value) => {
                there.insert(key, value);
            }
        }
    }
}

/// `kept` has what is left of each name at this place.
fn keep_in(map: &mut Map, kept: &[&str], access: Access) {
    let has = |outer: &str, inner: &str| {
        inner.strip_prefix(outer).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    };
    let stays = |key: &str| kept.iter().any(|name| has(key, name) || has(name, key));
    let mut out_of_reach = out_of_reach(map, access, stays).into_iter();
    map.retain(|key, value| {
        if out_of_reach.next() == Some(true) || kept.iter().any(|name| has(name, key)) {
            return true;
        }
        let below = kept.iter().filter_map(|name| name.strip_prefix(key.as_str())?.strip_prefix('.'));
        let below: Vec<&str> = below.collect();
        if let Value::Map(inner) = value
            && !below.is_empty()
        {
            keep_in(inner, &below, access);
        }
        !below.is_empty()
    });
}

/// For each key of an object, whether no path gets to it.
fn out_of_reach(map: &Map, access: Access, stays: impl Fn(&str) -> bool) -> Vec<bool> {
    let mut out: Vec<bool> = map.keys().map(|key| key.is_empty() || key.contains('.')).collect();
    if access == Access::Classic || !out.contains(&true) {
        return out;
    }
    // A path goes to the shortest key it can. In this order a key comes
    // right after those that its path starts with.
    let mut keys: Vec<(usize, &str)> = map.keys().map(String::as_str).enumerate().collect();
    keys.sort_unstable_by(|(_, one), (_, other)| one.split('.').cmp(other.split('.')));
    let mut before: Vec<&str> = Vec::new();
    for (at, key) in keys {
        while before
            .last()
            .is_some_and(|start| !key.strip_prefix(start).is_some_and(|rest| rest.starts_with('.')))
        {
            before.pop();
        }
        out[at] = !before.is_empty() || key.split('.').any(str::is_empty);
        if stays(key) {
            before.push(key);
        }
    }
    out
}

/// Why a part of a path is not a position in a list.
enum Position<'a> {
    NotANumber(&'a Path, &'a str),
    Outside(&'a Path, &'a str, usize),
    /// Lists have no fields to begin with.
    NotAllowed(&'a Path),
}

impl Position<'_> {
    fn plain(self) -> ruskdb_common::Problem {
        illegal(match self {
            Self::NotANumber(path, part) => format!(
                "[{part}] is not an integer, cannot be used as an index as part of path [{}]",
                path.text
            ),
            Self::Outside(path, part, len) => {
                let part = part.parse::<i32>().unwrap_or_default();
                format!(
                    "[{part}] is out of bounds for array with length [{len}] as part of path [{}]",
                    path.text
                )
            }
            Self::NotAllowed(path) => format!("path [{}] is not valid", path.text),
        })
    }

    fn explained(self) -> ruskdb_common::Problem {
        match self {
            Self::NotANumber(_, part) => {
                let cause = not_a_number(part);
                self.plain().because(cause)
            }
            _ => self.plain(),
        }
    }
}

fn position<'a>(path: &'a Path, from: usize, access: Access, len: usize) -> Result<usize, Position<'a>> {
    let part = path.part(from);
    if access == Access::Flexible {
        return Err(Position::NotAllowed(path));
    }
    let Ok(number) = part.parse::<i32>() else { return Err(Position::NotANumber(path, part)) };
    match usize::try_from(number) {
        Ok(at) if at < len => Ok(at),
        _ => Err(Position::Outside(path, part, len)),
    }
}

/// The path goes on where there is nothing to go into.
#[cold]
fn dead_end(verb: &str, path: &Path, from: usize, at: &Value) -> ruskdb_common::Problem {
    let part = path.part(from);
    let from = match (verb, at) {
        ("set", Value::Null) => "with null parent".to_string(),
        ("set", other) => format!("with parent object of type [{}]", other.class()),
        (_, Value::Null) => "from null".to_string(),
        (_, other) => format!("from object of type [{}]", other.class()),
    };
    illegal(format!("cannot {verb} [{part}] {from} as part of path [{}]", path.text))
}

#[cold]
pub fn not_castable(path: &Path, value: &Value, to: &str) -> ruskdb_common::Problem {
    illegal(format!("field [{}] of type [{}] cannot be cast to [{to}]", path.text, value.class()))
}

/// The rules for what metadata can be.
fn check_meta(key: &str, value: &Value) -> Result<()> {
    let wanted = match key {
        "_type" => return Err(illegal("_type cannot be updated")),
        "_index" | "_id" | "_routing" | "_version_type" => "java.lang.String",
        "_dynamic_templates" => "java.util.Map",
        _ => "java.lang.Number",
    };
    let fits = match (wanted, value) {
        (_, Value::Null) if key == "_version" => return Err(illegal("_version cannot be null")),
        (_, Value::Null) | ("java.lang.String", Value::Str(_)) | ("java.util.Map", Value::Map(_)) => true,
        ("java.lang.Number", Value::Int(_) | Value::Long(_)) => true,
        ("java.lang.Number", Value::Big(_) | Value::Float(_) | Value::Double(_)) => {
            return Err(illegal(format!(
                "{key} may only be set to an int or a long but was [{}] with type [{}]",
                value.show(),
                value.class()
            )));
        }
        _ => false,
    };
    if !fits {
        return Err(illegal(format!(
            "{key} [{}] is wrong type, expected assignable to [{wanted}], not [{}]",
            value.show(),
            value.class()
        )));
    }
    match value.as_str() {
        Some(kind) if key == "_version_type" && !VERSION_TYPES.contains(&kind) => Err(illegal(format!(
            "{key} must be a null or one of [{}] but was [{kind}] with type [java.lang.String]",
            VERSION_TYPES.join(", ")
        ))),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::read;

    fn document(text: &str) -> Document {
        let Value::Map(source) = read(text).unwrap() else { panic!("{text}") };
        Document::new("i", Some("1"), source).unwrap()
    }

    fn path(text: &str) -> Path {
        Path::new(text).unwrap()
    }

    fn source(document: &Document) -> String {
        Value::Map(document.source.clone()).to_json()
    }

    const NESTED: &str = r#"{"nul":null,"s":"x","a":[1,{"b":2},[3]],"m":{"k":{}}}"#;

    #[test]
    fn values_are_found_and_changed() {
        let mut document = document(NESTED);
        assert_eq!(document.get(&path("a.1.b")).unwrap(), &Value::Int(2));
        assert_eq!(document.get(&path("_source.a.2.0")).unwrap(), &Value::Int(3));
        assert_eq!(document.get(&path("_index")).unwrap(), &Value::from("i"));
        document.set(&path("a.2.0"), "new").unwrap();
        document.set(&path("m.k.z.w"), 7i64).unwrap();
        document.set(&path("_ingest.x.y"), true).unwrap();
        document.set(&path("_routing"), "r").unwrap();
        assert_eq!(document.remove(&path("a.0")).unwrap(), Value::Int(1));
        document.append(&path("s"), vec!["y".into()], true).unwrap();
        document.append(&path("new"), vec!["y".into(), "y".into()], false).unwrap();
        let expected =
            r#"{"nul":null,"s":["x","y"],"a":[{"b":2},["new"]],"m":{"k":{"z":{"w":7}}},"new":["y"]}"#;
        assert_eq!(source(&document), expected);
        assert_eq!(document.get(&path("_ingest.x.y")).unwrap(), &Value::Bool(true));
        assert_eq!(document.meta_text("_routing"), Some("r"));
        document.keep(&["a.b".into(), "m.k.z".into()]);
        assert_eq!(source(&document), r#"{"a":[{"b":2},["new"]],"m":{"k":{"z":{"w":7}}}}"#);
    }

    /// Members that are called like metadata a document may but need not have
    /// are part of the source, out of sight.
    #[test]
    fn members_called_like_metadata_stay() {
        let text = r#"{"_type":"x","_if_seq_no":3,"n":1}"#;
        let mut odd = document(text);
        for name in ["_type", "_if_seq_no"] {
            assert!(!odd.has(&path(name)) && odd.remove(&path(name)).is_err(), "{name}");
        }
        assert_eq!(odd.whole(), r#"{"n":1,"_index":"i","_id":"1"}"#);
        let Value::Map(whole) = read(r#"{"m":2,"_index":"j","_id":null}"#).unwrap() else { panic!() };
        odd.replace(whole).unwrap();
        assert_eq!(source(&odd), r#"{"_type":"x","_if_seq_no":3,"m":2}"#);
        assert_eq!((odd.meta_text("_index"), odd.get(&path("_id")).unwrap()), (Some("j"), &Value::Null));
        odd.keep(&["m".into()]);
        assert_eq!(source(&odd), r#"{"_type":"x","_if_seq_no":3,"m":2}"#);
        let twice = odd.set(&path("_if_seq_no"), 5i64).unwrap_err().reason;
        assert_eq!(twice, "unexpected metadata [_if_seq_no:3] in source");
        let Value::Map(always) = read(r#"{"_version":1}"#).unwrap() else { panic!() };
        assert!(Document::new("i", None, always).is_err());
    }

    /// One that has no id yet can be asked for it, and it can be taken away.
    #[test]
    fn an_id_may_be_yet_to_come() {
        let mut document = Document::new("i", None, Map::new()).unwrap();
        assert_eq!(document.get(&path("_id")).unwrap(), &Value::Null);
        assert_eq!(document.whole(), r#"{"_index":"i","_id":null}"#);
        assert_eq!(document.remove(&path("_id")).unwrap(), Value::Null);
        assert!(!document.has(&path("_id")));
    }

    #[test]
    fn says_why_a_path_leads_nowhere() {
        let mut document = document(NESTED);
        for (at, get, set) in [
            ("nul.x", "cannot resolve [x] from null as", "cannot set [x] with null parent as"),
            ("nul.x.y", "cannot resolve [x] from null as", "cannot resolve [x] from null as"),
            (
                "s.x",
                "cannot resolve [x] from object of type [java.lang.String] as",
                "cannot set [x] with parent object of type [java.lang.String] as",
            ),
            ("a.7", "[7] is out of bounds for array with", "[7] is out of bounds for array with length [3]"),
            ("a.x", "[x] is not an integer, cannot be", "[x] is not an integer, cannot be used as an index"),
        ] {
            let why = document.get(&path(at)).unwrap_err().reason;
            assert!(why.starts_with(get) && why.ends_with(&format!("part of path [{at}]")), "{why}");
            let why = document.set(&path(at), 1i64).unwrap_err().reason;
            assert!(why.starts_with(set), "{why}");
        }
        let missing = document.get(&path("m.zz.q")).unwrap_err().reason;
        assert_eq!(missing, "field [zz] not present as part of path [m.zz.q]");
        for bad in ["", "a..b", ".", "_ingest."] {
            assert!(Path::new(bad).is_err(), "{bad}");
        }
        assert_eq!(source(&document), NESTED);
        for (key, value) in [("_id", 5i64.into()), ("_version", Value::Null), ("_version_type", "x".into())] {
            assert!(document.set(&path(key), value).is_err(), "{key}");
        }
        assert!(document.remove(&path("_version")).is_err());
    }

    #[test]
    fn dots_can_be_part_of_keys() {
        let text = r#"{"a.b.c":1,"a":{"b.d":2,"x":{"y":3}},"l":[{"p":1}],"q.r":{"s":5}}"#;
        let mut document = document(text);
        document.access = Access::Flexible;
        assert_eq!(document.get(&path("a.b.d")).unwrap(), &Value::Int(2));
        assert_eq!(document.get(&path("q.r.s")).unwrap(), &Value::Int(5));
        assert!(document.get(&path("a.b.c")).is_err());
        assert_eq!(document.get(&path("l.0")).unwrap_err().reason, "path [l.0] is not valid");
        document.set(&path("a.x.k.l"), 1i64).unwrap();
        document.set(&path("q.r.s"), 6i64).unwrap();
        document.set(&path("m.n"), 7i64).unwrap();
        document.remove(&path("a.b.d")).unwrap();
        assert_eq!(
            source(&document),
            r#"{"a.b.c":1,"a":{"x":{"y":3,"k.l":1}},"l":[{"p":1}],"q.r":{"s":6},"m.n":7}"#
        );
    }

    #[test]
    fn dotted_names_are_kept() {
        let text =
            r#"{"log.level":1,"a":{"b":1,"b.x":2,"c.d":3,"e":4},"a.b":5,"tmp":6,"m":{"k.l":{"n":1,"o":2}}}"#;
        for (kept, classic, flexible) in [
            ("log.level", r#"{"log.level":1,"a.b":5}"#, r#"{"log.level":1}"#),
            ("log", r#"{"log.level":1,"a.b":5}"#, r#"{"log.level":1}"#),
            (
                "a.b",
                r#"{"log.level":1,"a":{"b":1,"b.x":2,"c.d":3},"a.b":5}"#,
                r#"{"a":{"b":1,"b.x":2},"a.b":5}"#,
            ),
            ("m.k.l.n", r#"{"log.level":1,"a.b":5,"m":{"k.l":{"n":1,"o":2}}}"#, r#"{"m":{"k.l":{"n":1}}}"#),
        ] {
            for (access, expected) in [(Access::Classic, classic), (Access::Flexible, flexible)] {
                let mut document = document(text);
                document.access = access;
                document.keep(&[kept.to_string()]);
                assert_eq!(source(&document), expected, "{kept} {access:?}");
            }
        }
    }

    #[test]
    fn documents_stay_small() {
        let mut document = document(r#"{"a":"0123456789"}"#);
        for _ in 0..200 {
            let half = document.get(&path("a")).unwrap().clone();
            if document.set(&path("a"), Value::List(vec![half.clone(), half])).is_err() {
                assert!(document.size() < 3 * LARGEST);
                return;
            }
        }
        panic!("it grew without end");
    }
}
