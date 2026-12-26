//! A source in the form Elasticsearch gives one that it puts together from
//! the values of the fields: objects instead of names with dots, and the
//! values of a field together, in the order and the way its column has them.
//! What the fields cannot give back stays as it was sent.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};

use ruskdb_common::{FieldType, Kind, java_text};
use ruskdb_geo::{Point, points_in};
use serde_json::{Map, Number, Value, json};

use crate::document::{Node, is_longer};
use crate::flattened::{Found, each_value};
use crate::mapper::{DocMapper, MappedField};
use crate::ranges::{float_value, place_of, place_of_ip};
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
/// `targets` are the fields that get copies of values.
pub(crate) fn forms(fields: &[MappedField], targets: &HashSet<&str>) -> Vec<(usize, Form)> {
    let column = |field: &MappedField| field.fast && !field.keeps_original;
    // A text field's own values are as good as those of its first sub-field
    // that has all of them.
    let mut keywords = HashMap::new();
    for (number, field) in fields.iter().enumerate() {
        if field.sub_field && field.kind == Kind::Keyword && column(field) {
            keywords.entry(field.source.as_str()).or_insert(number);
        }
    }
    let form = |(number, field): (usize, &MappedField)| {
        let (stored, own) =
            (Form::Stored { field: number }, Form::Column { field: number, sub_field: false });
        let form = match field.kind {
            // A field whose values go elsewhere too, or come from elsewhere,
            // does not have just those that were given for it.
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
            Kind::Keyword
            | Kind::Boolean
            | Kind::Date
            | Kind::DateNanos
            | Kind::Ip
            | Kind::Binary
            | Kind::Flattened
            | Kind::GeoPoint
                if column(field) =>
            {
                own
            }
            kind if (kind.is_numeric() || kind.ends().is_some()) && column(field) => own,
            _ => Form::Given,
        };
        (number, form)
    };
    fields.iter().enumerate().filter(|(_, field)| !field.sub_field).map(form).collect()
}

/// Objects within objects that a synthetic source makes of the dots in a key
/// of a flattened field. JSON that is deeper than some hundred cannot be read
/// again.
const NESTED: usize = 50;

/// Puts a value where the dots in its key lead. They stay in it if there is
/// something else on the way.
fn put(out: &mut Map<String, Value>, key: &str, value: Value, room: usize) {
    if let Some((first, rest)) = key.split_once('.').filter(|_| room > 0)
        && let Value::Object(inner) = out.entry(first).or_insert_with(|| Map::new().into())
    {
        return put(inner, rest, value, room - 1);
    }
    out.insert(key.to_string(), value);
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
    /// What was given for the points of a field at each place, and whether it
    /// is to stay as it was.
    Points(&'v Node, Vec<&'v Value>, bool),
    /// The objects of a flattened field, or what is at a key of one.
    Flat(&'v Node, Vec<(Option<&'v str>, &'v Value)>),
    /// Objects that are indexed one by one, and so stay apart.
    Nested(Vec<Object<'v>>),
}

impl<'v> Object<'v> {
    fn give(&mut self, name: &str, value: &'v Value) {
        match self.0.entry(name.to_string()) {
            Entry::Vacant(free) => drop(free.insert(Slot::Given(vec![value]))),
            Entry::Occupied(mut found) => match found.get_mut() {
                Slot::Given(values)
                | Slot::Values(_, values)
                | Slot::Points(_, values, _)
                | Slot::Object(_, values) => values.push(value),
                Slot::Flat(_, values) => values.push((None, value)),
                Slot::Nested(_) => {}
            },
        }
    }

    /// Something for the points of the field `name`.
    fn give_points(&mut self, node: &'v Node, name: &str, value: &'v Value, kept: bool) {
        match self.0.entry(name.to_string()).or_insert_with(|| Slot::Points(node, Vec::new(), false)) {
            Slot::Points(_, values, is_kept) => {
                values.push(value);
                *is_kept |= kept;
            }
            _ => self.give(name, value),
        }
    }

    /// Something of the flattened field `name`.
    fn give_flat(&mut self, node: &'v Node, name: &str, key: Option<&'v str>, value: &'v Value) {
        match self.0.entry(name.to_string()).or_insert_with(|| Slot::Flat(node, Vec::new())) {
            Slot::Flat(_, values) => values.push((key, value)),
            Slot::Given(values)
            | Slot::Values(_, values)
            | Slot::Points(_, values, _)
            | Slot::Object(_, values) => values.push(value),
            Slot::Nested(_) => {}
        }
    }

    /// One more of the nested objects `name`. `None` if something else is
    /// there.
    fn nested(&mut self, name: &str) -> Option<&mut Self> {
        match self.0.entry(name.to_string()).or_insert_with(|| Slot::Nested(Vec::new())) {
            Slot::Nested(objects) => {
                objects.push(Self::default());
                objects.last_mut()
            }
            _ => None,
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
    /// The fields that the numbers of a node stand for.
    fn fields(&self, node: &Node) -> &'v [MappedField] {
        let nested = node.level.and_then(|number| self.mapper.levels().get(number));
        &nested.map_or(self.mapper, |level| &level.mapper).fields
    }

    /// The fields of an object. `listed` says whether it is in a list.
    fn object(&self, node: &'v Node, object: &'v Map<String, Value>, listed: bool, out: &mut Object<'v>) {
        for (key, value) in object {
            self.entry(node, key, value, listed, out);
        }
    }

    fn entry(&self, node: &'v Node, key: &'v str, value: &'v Value, listed: bool, out: &mut Object<'v>) {
        if node.dotted.is_some() {
            return self.dotted(node, "", key, value, listed, out);
        }
        // Dots at the end mean nothing.
        let key = key.trim_end_matches('.');
        let (name, rest) = key.split_once('.').map_or((key, None), |(name, rest)| (name, Some(rest)));
        match (node.children.get(name), rest) {
            (None, None) => out.give(name, value),
            (Some(child), None) => self.found(child, name, value, listed, out),
            (Some(child), Some(rest)) if !child.disabled && !child.leaf && child.keep != Keep::All => {
                let object = if child.nested { out.nested(name) } else { out.object(name) };
                match object {
                    Some(object) => self.entry(child, rest, value, listed && !child.nested, object),
                    None => out.give(key, value),
                }
            }
            (Some(child), Some(rest))
                if child.flat && child.form != Form::Given && child.keep == Keep::None =>
            {
                out.give_flat(child, name, Some(rest), value);
            }
            (_, Some(rest)) => out.give_dotted(name, rest, value),
        }
    }

    /// The same in an object whose fields have names with dots, for something
    /// inside of `before`.
    fn dotted(
        &self,
        mut node: &'v Node,
        before: &str,
        key: &'v str,
        value: &'v Value,
        listed: bool,
        out: &mut Object<'v>,
    ) {
        let full = if before.is_empty() { key.to_owned() } else { format!("{before}.{key}") };
        let mut end = full.len() - key.len();
        for part in key.split('.') {
            let Some(child) = node.children.get(part) else { return out.give(&full, value) };
            end += part.len();
            let is_all = end == full.len();
            if child.nested && is_all {
                return self.found(child, &full, value, listed, out);
            }
            let rest = &key[key.len() - (full.len() - end).saturating_sub(1)..];
            if child.nested {
                let is_open = !child.disabled && child.keep != Keep::All;
                return match is_open.then(|| out.nested(&full[..end])).flatten() {
                    Some(object) => self.entry(child, rest, value, false, object),
                    None => out.give(&full, value),
                };
            }
            if child.flat && !is_all {
                return match child.form != Form::Given && child.keep == Keep::None {
                    true => out.give_flat(child, &full[..end], Some(rest), value),
                    false => out.give(&full, value),
                };
            }
            end += 1;
            node = child;
        }
        self.found_dotted(node, &full, value, listed, out);
    }

    fn found_dotted(&self, node: &'v Node, name: &str, value: &'v Value, listed: bool, out: &mut Object<'v>) {
        let holds_more = |item: &Value| item.is_object() || item.is_array();
        match value {
            Value::Object(object) if node.holds_fields() => {
                object.iter().for_each(|(key, value)| self.dotted(node, name, key, value, listed, out));
            }
            Value::Array(items) if node.holds_fields() && items.iter().any(holds_more) => {
                items.iter().for_each(|item| self.found_dotted(node, name, item, true, out));
            }
            _ if node.leaf => self.found(node, name, value, listed, out),
            Value::Null => {}
            _ => out.give(name, value),
        }
    }

    /// The value of a field or an object that is mapped.
    fn found(&self, node: &'v Node, name: &str, value: &'v Value, listed: bool, out: &mut Object<'v>) {
        let listed = listed || value.is_array();
        let kept = node.keep == Keep::All || (node.keep == Keep::Arrays && listed && !node.nested);
        match value {
            _ if node.point && !node.disabled => out.give_points(node, name, value, kept),
            _ if node.disabled || kept => out.give(name, value),
            _ if node.leaf && node.form == Form::Given => {
                if !value.is_null() || self.reads_nulls(node) {
                    out.give(name, value);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| self.found(node, name, item, true, out)),
            value if node.flat => out.give_flat(node, name, None, value),
            value if node.leaf => match out.0.entry(name.to_string()) {
                Entry::Vacant(free) => drop(free.insert(Slot::Values(node, vec![value]))),
                Entry::Occupied(mut found) => match found.get_mut() {
                    Slot::Values(_, values)
                    | Slot::Given(values)
                    | Slot::Points(_, values, _)
                    | Slot::Object(_, values) => {
                        values.push(value);
                    }
                    Slot::Flat(_, values) => values.push((None, value)),
                    Slot::Nested(_) => {}
                },
            },
            Value::Object(fields) if node.nested => match out.nested(name) {
                Some(object) => self.object(node, fields, false, object),
                None => out.give(name, value),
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
                Slot::Points(node, values, kept) => self.points(node, &values, kept)?,
                Slot::Values(node, values) => self.values(node, values)?,
                Slot::Flat(node, values) => self.flat(node, values)?,
                Slot::Nested(objects) => {
                    let empty = || Value::Object(Map::new());
                    let written = objects.into_iter().map(|object| self.write(object).unwrap_or_else(empty));
                    let mut written: Vec<Value> = written.collect();
                    if written.len() == 1 { written.pop()? } else { written.into() }
                }
            };
            Some((name, value))
        });
        let written: Map<String, Value> = written.collect();
        (!written.is_empty()).then_some(Value::Object(written))
    }

    /// The values of a flattened field: those of the keys with fields of
    /// their own, and an object made of the other keys. A key may go on where
    /// one with a field ends, so these have to be there first.
    fn flat(&self, node: &'v Node, values: Vec<(Option<&'v str>, &'v Value)>) -> Option<Value> {
        let Form::Column { field, .. } = node.form else { return None };
        let field = &self.fields(node)[field];
        let mut words: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
        let mut own = Object::default();
        for (before, value) in values {
            let read = each_value(Some(node), before, value, usize::MAX, &mut |key, found, value| {
                if let Found::Mapped(inner) = found {
                    self.found(inner, key, value, false, &mut own);
                    return Ok(());
                }
                let value = if value.is_null() { field.null_value.as_ref() } else { Some(value) };
                let Some(word) = value.and_then(|value| self.written.word(value, true)) else {
                    return Ok(());
                };
                if !words.contains_key(key) {
                    words.insert(key.to_string(), Default::default());
                }
                if let Some((held, left_out)) = words.get_mut(key) {
                    let fits = field.ignore_above.is_none_or(|most| !is_longer(&word, most));
                    if fits { held } else { left_out }.push(word.into_owned());
                }
                Ok(())
            });
            read.ok()?;
        }
        let mut out = match self.write(own) {
            Some(Value::Object(own)) => own,
            _ => Map::new(),
        };
        for (key, (mut held, mut left_out)) in words {
            if !field.flat.is_some_and(|flat| flat.keeps_order) {
                held.sort_unstable();
                held.dedup();
            }
            left_out.sort_unstable();
            left_out.dedup();
            held.append(&mut left_out);
            let value = if held.len() == 1 { held.pop().into() } else { held.into() };
            put(&mut out, &key, value, NESTED);
        }
        (!out.is_empty()).then_some(Value::Object(out))
    }

    /// Whether nulls have a value there. It would be gone if such a document
    /// was written once more without them.
    fn reads_nulls(&self, node: &Node) -> bool {
        node.fields().any(|number| self.fields(node)[number].null_value.is_some())
    }

    /// What was given for points, so that it is read as the same points again,
    /// and as nothing where it was none.
    fn points(&self, node: &Node, given: &[&Value], kept: bool) -> Option<Value> {
        let is_given = kept || node.form == Form::Given;
        if let (true, [value]) = (is_given, given) {
            return (kept || !value.is_null() || self.reads_nulls(node)).then(|| (*value).clone());
        }
        let mut fields = node.fields().map(|number| &self.fields(node)[number]);
        let field = fields.find(|field| !field.sub_field)?;
        let (mut held, mut all) = (Vec::new(), Vec::new());
        for value in given.iter().flat_map(|value| points_in(value)) {
            match value.map(|value| (value, field.taken(value))) {
                Ok((_, Ok(None))) => {}
                Ok((_, Ok(Some(scalar)))) if !is_given => held.push(scalar),
                Ok((value, Ok(Some(_)))) => all.push(among_others(value, field.kind)),
                Ok((value, Err(_))) | Err(value) => all.push(value.clone()),
            }
        }
        if !is_given {
            held.sort_by(|a, b| order(a).cmp(&order(b)));
            all.sort_by_key(|value| (value.is_string(), value.is_string().then(|| java_text(value))));
            all.splice(0..0, held.into_iter().filter_map(|scalar| shown(field, scalar)));
        }
        // A list that begins with a number would be one point.
        if all.len() > 1 && all[0].is_number() {
            match all.iter().position(|value| !value.is_number()) {
                Some(other) => all[..=other].rotate_right(1),
                None => all[0] = Value::Array(vec![all[0].take()]),
            }
        }
        // As would a list that is on its own, or its items.
        let is_open = |value: &Value| {
            value.as_array().is_some_and(|items| items.is_empty() || !items.iter().all(Value::is_number))
        };
        match &all[..] {
            [] => None,
            [value] if !is_open(value) => all.pop(),
            _ => Some(all.into()),
        }
    }

    fn values(&self, node: &Node, values: Vec<&Value>) -> Option<Value> {
        let text = |value: &Value| match value.as_f64().filter(|_| value.is_f64()) {
            Some(_) => self.written.number(value).map_or_else(|| java_text(value), str::to_owned),
            None => java_text(value),
        };
        let (mut held, mut left_out) = (Vec::new(), Vec::new());
        let (Form::Column { field, .. } | Form::Stored { field }) = node.form else { return None };
        let field = &self.fields(node)[field];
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

/// A point as it can be in a list with others, where one that is a list itself
/// has to have numbers only.
fn among_others(point: &Value, kind: Kind) -> Value {
    match point.as_array().map(Vec::as_slice) {
        Some([x, y, height @ ..])
            if point.as_array().is_some_and(|all| !all.iter().all(Value::is_number)) =>
        {
            let mut point = match kind {
                Kind::Point => json!({ "x": x, "y": y }),
                _ => json!({ "lat": y, "lon": x }),
            };
            if let [height] = height {
                point["z"] = height.clone();
            }
            point
        }
        _ => point.clone(),
    }
}

fn is_number(scalar: &Scalar) -> bool {
    !matches!(scalar, Scalar::Text(_) | Scalar::Ip(_) | Scalar::Binary(_) | Scalar::Range(_))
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
fn order(scalar: &Scalar) -> (i128, i128, &[u8]) {
    match scalar {
        Scalar::Text(text) => (0, 0, text.as_bytes()),
        Scalar::Binary(bytes) => (0, 0, bytes),
        Scalar::Long(n) => ((*n).into(), 0, &[]),
        Scalar::Date(nanos) => (*nanos, 0, &[]),
        Scalar::UnsignedLong(n) => ((*n).into(), 0, &[]),
        Scalar::Boolean(b) => (i128::from(*b), 0, &[]),
        Scalar::Double(n) => (place_of(*n), 0, &[]),
        Scalar::Ip(ip) => (place_of_ip(*ip), 0, &[]),
        Scalar::Range(span) => (span.from, span.to, &[]),
        Scalar::Point(point) => (point.held().into(), 0, &[]),
        // These stay as they were given.
        Scalar::Place(_) | Scalar::Shape(_) => (0, 0, &[]),
    }
}

fn shown(field: &MappedField, scalar: Scalar) -> Option<Value> {
    Some(match scalar {
        Scalar::Text(text) => text.into(),
        Scalar::Long(n) => n.into(),
        Scalar::UnsignedLong(n) => n.into(),
        Scalar::Double(n) if matches!(field.kind, Kind::Float | Kind::HalfFloat) => float_value(n),
        Scalar::Double(n) => Number::from_f64(n)?.into(),
        Scalar::Boolean(b) => b.into(),
        Scalar::Date(nanos) => field.reading().format.format(nanos, None).ok()?.into(),
        Scalar::Ip(ip) => ip_text(ip).into(),
        Scalar::Binary(bytes) => base64_text(&bytes).into(),
        Scalar::Range(span) => field.reading().ends.as_ref()?.show_span(span, &field.reading().format),
        Scalar::Point(point) => {
            let Point { lat, lon } = Point::of_held(point.held());
            json!({ "lat": lat, "lon": lon })
        }
        Scalar::Place(place) => json!({ "x": place.x, "y": place.y }),
        Scalar::Shape(shape) => shape.to_json(),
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
        let source = Source { mapper: self, written: Written::new(raw, value) };
        let mut out = Object::default();
        source.object(root, object, false, &mut out);
        source.write(out).unwrap_or_else(|| Value::Object(Map::new()))
    }
}

#[cfg(test)]
mod tests {
    use ruskdb_common::{IndexConfig, Mapping};
    use ruskdb_geo::{Rules, read_point};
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
    fn flattened_values_are_put_where_their_keys_lead() {
        let flattened = |options: Value| {
            let mut field = json!({ "type": "flattened" });
            field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
            field
        };
        let deep = vec!["k"; 300].join(".");
        for (options, given, expected) in [
            (
                json!({}),
                r#"{"f":{"b":["y",2.50,"y",true],"a":{"c":[{"d":3},{"d":1}]},"a.c.d":2,"e":{},"n":null}}"#,
                json!({ "a": { "c": { "d": ["1", "2", "3"] } }, "b": ["2.50", "true", "y"] }),
            ),
            (json!({}), r#"{"f.a":"x","f":[{"a.b":"y"},{"a":"w"}]}"#, json!({ "a": ["w", "x"], "a.b": "y" })),
            (json!({}), r#"{"f":{"":{"":"x"}}}"#, json!({ "": { "": "x" } })),
            (json!({ "null_value": "N" }), r#"{"f":{"a":[null,"b"]}}"#, json!({ "a": ["N", "b"] })),
            (json!({ "ignore_above": 1 }), r#"{"f":{"a":["cc","b"]}}"#, json!({ "a": ["b", "cc"] })),
            (
                json!({ "preserve_leaf_arrays": "exact" }),
                r#"{"f":{"a":["c",1,"c"]}}"#,
                json!({ "a": ["c", "1", "c"] }),
            ),
            (json!({ "doc_values": false }), r#"{"f":{"a":["c",1,"c"]}}"#, json!({ "a": ["c", 1, "c"] })),
            (
                json!({ "properties": { "a": { "type": "long" }, "b.c": { "type": "keyword" } } }),
                r#"{"f":{"a":"1","a.b":2,"a.b.c":3,"a.":4,"b":5,"b.c":["v","u"],"b.c.d":6,"b.d":7}}"#,
                json!({
                    "a": 1, "a.": "4", "a.b": "2", "a.b.c": "3",
                    "b": "5", "b.c": ["u", "v"], "b.c.d": "6", "b.d": "7",
                }),
            ),
            (
                json!({ "properties": { "a": { "type": "keyword" } } }),
                r#"{"f":{"a":["y",{"b":1},["x",{"b":[2.50]}]]}}"#,
                json!({ "a": ["x", "y"], "a.b": ["1", "2.50"] }),
            ),
            (
                json!({ "properties": { "h.n": { "type": "long" }, "i": { "type": "ip" } } }),
                r#"{"f":{"h":{"n":[2,"1"],"m":3},"i":"::1","j":4}}"#,
                json!({ "h": { "m": "3" }, "h.n": [1, 2], "i": "::1", "j": "4" }),
            ),
        ] {
            let mapping = json!({ "properties": { "f": flattened(options) } });
            let once = rewrite(&mapping, None, given);
            assert_eq!(once, json!({ "f": expected }), "{mapping}");
            assert_eq!(rewrite(&mapping, None, &once.to_string()), once, "{mapping}");
        }
        let mapping = json!({ "properties": { "f": flattened(json!({})) } });
        assert_eq!(rewrite(&mapping, None, r#"{"f":{"e":[{}],"n":null}}"#), json!({}));
        let text = rewrite(&mapping, None, &json!({ "f": { deep: 1 } }).to_string()).to_string();
        assert!(serde_json::from_str::<Value>(&text).is_ok());
    }

    #[test]
    fn points_have_the_precision_of_their_column() {
        let near = |lat: f64, lon: f64| {
            let point = Point::of_held(Point { lat, lon }.held());
            json!({ "lat": point.lat, "lon": point.lon })
        };
        let list = "[\"5,6\",[1,2],{\"lat\":-41.12,\"lon\":-71.34},\"5,6\"]";
        let sorted = json!([near(-41.12, -71.34), near(2.0, 1.0), near(5.0, 6.0), near(5.0, 6.0)]);
        for (options, given, expected) in [
            (json!({}), "[1,2]", near(2.0, 1.0)),
            (json!({}), "\"POINT (1 2)\"", near(2.0, 1.0)),
            (json!({}), list, sorted.clone()),
            (json!({ "index": false }), list, sorted),
            (json!({ "null_value": "3,4" }), "[null,\"1,2\"]", json!([near(1.0, 2.0), near(3.0, 4.0)])),
            (json!({ "doc_values": false }), "[\"5,6\",\"1,2\"]", json!(["5,6", "1,2"])),
            (json!({ "synthetic_source_keep": "all" }), "[1,2]", json!([1, 2])),
        ] {
            let mut field = json!({ "type": "geo_point" });
            field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
            let mapping = json!({ "properties": { "f": field } });
            let once = rewrite(&mapping, None, &format!(r#"{{"f":{given}}}"#));
            assert_eq!(once, json!({ "f": expected }), "{mapping} {given}");
            assert_eq!(rewrite(&mapping, None, &once.to_string()), once, "{mapping} {given}");
        }
        let mapping = json!({ "properties": { "o": { "properties": { "p": { "type": "geo_point" } } } } });
        assert_eq!(
            rewrite(&mapping, None, r#"{"o":[{"p":[3,4]},{"p":"1,2"}]}"#),
            json!({ "o": { "p": [near(1.0, 2.0), near(4.0, 3.0)] } })
        );
    }

    #[test]
    fn shapes_stay_as_they_were_given() {
        let line = json!({ "type": "LineString", "coordinates": [[1, 2], [3, 4]] });
        for (kind, given) in [
            ("geo_shape", json!("POINT (1 2)")),
            ("shape", json!([line, "BBOX (1, 2, 4, 3)"])),
            ("point", json!({ "y": 2, "x": 1.1 })),
            ("point", json!([[1.1, 2], "3,4"])),
        ] {
            for options in [json!({}), json!({ "index": false }), json!({ "doc_values": false })] {
                let mut field = json!({ "type": kind });
                field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
                let mapping = json!({ "properties": { "o": { "properties": { "g": field } } } });
                let document = json!({ "o": { "g": given } });
                assert_eq!(rewrite(&mapping, None, &document.to_string()), document, "{mapping}");
            }
        }
    }

    #[test]
    fn nulls_stay_where_they_have_a_value() {
        let point = "POINT (7 8)";
        for field in [
            json!({ "type": "point", "null_value": point }),
            json!({ "type": "geo_point", "null_value": point, "doc_values": false }),
            json!({ "type": "integer", "null_value": 7, "doc_values": false }),
            json!({ "type": "keyword", "null_value": "N", "copy_to": "all" }),
        ] {
            let inner = json!({ "f": field });
            let mapping = json!({ "properties": {
                "f": field, "all": { "type": "keyword" }, "o": { "properties": inner },
                "n": { "type": "nested", "properties": inner }
            } });
            for given in [
                json!({ "f": null }),
                json!({ "o": { "f": null } }),
                json!({ "n": [{ "f": null }, {}] }),
                json!({ "f": [null, null] }),
            ] {
                assert_eq!(rewrite(&mapping, None, &given.to_string()), given, "{field}");
            }
        }
        for field in [json!({ "type": "point" }), json!({ "type": "integer", "doc_values": false })] {
            let mapping = json!({ "properties": { "f": field } });
            assert_eq!(rewrite(&mapping, None, r#"{"f":null}"#), json!({}));
        }
    }

    /// The points in what is at `o.p`, and what is none, in no order.
    fn points_of(document: &Value) -> (Vec<i64>, Vec<String>) {
        let objects = match &document["o"] {
            Value::Array(items) => items.iter().collect(),
            object => vec![object],
        };
        let (mut points, mut others) = (Vec::new(), Vec::new());
        for value in objects.into_iter().filter_map(|object| object.get("p")).flat_map(points_in) {
            match value.map(|value| (value, read_point(value, Rules::default()))) {
                Ok((Value::Null, _)) => {}
                Ok((_, Ok(point))) => points.push(point.held()),
                // A number that is no point may have got a list of its own.
                Ok((value, Err(_))) | Err(value) => others.push(match value.as_array().map(Vec::as_slice) {
                    Some([number @ Value::Number(_)]) => number.to_string(),
                    _ => value.to_string(),
                }),
            }
        }
        points.sort_unstable();
        others.sort_unstable();
        (points, others)
    }

    /// A mapping with the points `o.p`.
    fn with_points(options: &Value) -> Value {
        let mut field = json!({ "type": "geo_point", "ignore_malformed": true });
        field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        json!({ "properties": { "o": { "properties": { "p": field } } } })
    }

    #[test]
    fn what_is_written_for_points_is_read_as_the_same_points() {
        let values = [
            json!(5),
            json!(-7.5),
            json!("9,9"),
            json!("no point"),
            json!(null),
            json!([]),
            json!([[]]),
            json!([5]),
            json!([1, 2]),
            json!([1, "2"]),
            json!([1, "2", 3]),
            json!(["-71.34", 41.12]),
            json!([[1, "2"]]),
            json!([[1, 2], [3, 4]]),
            json!([["1", "2"], [3, 4]]),
            json!([null, "x", 5]),
            json!([true, 1, 2]),
            json!({ "lat": 1 }),
            json!({ "lat": 2, "lon": "1" }),
        ];
        let single = values.iter().map(|value| json!({ "p": value }));
        let pairs = values.iter().flat_map(|a| values.iter().map(move |b| json!([{ "p": a }, { "p": b }])));
        let documents: Vec<Value> = single.chain(pairs).map(|objects| json!({ "o": objects })).collect();
        for options in [
            json!({}),
            json!({ "doc_values": false }),
            json!({ "synthetic_source_keep": "all" }),
            json!({ "synthetic_source_keep": "arrays" }),
        ] {
            let mapping = with_points(&options);
            for document in &documents {
                let once = rewrite(&mapping, None, &document.to_string());
                assert_eq!(points_of(&once), points_of(document), "{options} {document} {once}");
                let twice = rewrite(&mapping, None, &once.to_string());
                assert_eq!(points_of(&twice), points_of(document), "{options} {document} {twice}");
                // What was in a list may be on its own now, and is not kept then.
                if options["synthetic_source_keep"] != "arrays" {
                    assert_eq!(twice, once, "{options} {document}");
                }
            }
        }
    }

    #[test]
    fn values_for_points_from_several_places_are_put_together() {
        let point = |lat: f64, lon: f64| {
            let point = Point::of_held(Point { lat, lon }.held());
            json!({ "lat": point.lat, "lon": point.lon })
        };
        let given = json!({ "doc_values": false });
        for (options, document, expected) in [
            // Together these would be a point, which none of them is.
            (&json!({}), json!({ "o": { "p": ["no point", 41.12] } }), json!(["no point", 41.12])),
            (&json!({}), json!({ "o": [{ "p": 5 }, { "p": 6 }] }), json!([[5], 6])),
            (&json!({}), json!({ "o": [{ "p": 5 }, { "p": "9,9" }] }), json!([point(9.0, 9.0), 5])),
            (&given, json!({ "o": [{ "p": 5 }, { "p": "9,9" }] }), json!(["9,9", 5])),
            // Each of these is one.
            (&json!({}), json!({ "o.p": [1, 2], "o": { "p": 5 } }), json!([point(2.0, 1.0), 5])),
            (
                &given,
                json!({ "o": [{ "p": [1, "2"] }, { "p": [[3, 4], "5,6"] }] }),
                json!([{ "lat": "2", "lon": 1 }, [3, 4], "5,6"]),
            ),
        ] {
            let once = rewrite(&with_points(options), None, &document.to_string());
            assert_eq!(once, json!({ "o": { "p": expected } }), "{options} {document}");
        }
        for options in [given, json!({ "synthetic_source_keep": "all" })] {
            let once = rewrite(&with_points(&options), None, r#"{"o.p":[1,2],"o":{"p":[3,4]}}"#);
            let both = json!({ "o": { "p": [[1, 2], [3, 4]] } });
            assert_eq!(points_of(&once), points_of(&both), "{options} {once}");
        }
    }

    #[test]
    fn names_keep_their_dots_where_there_are_no_objects() {
        let long = json!({ "type": "long" });
        let fields = json!({
            "a": { "type": "keyword" }, "a.b": long, "o.x": long, "f": { "type": "flattened" },
            "k": { "type": "long", "synthetic_source_keep": "arrays" }, "p": { "type": "geo_point" },
        });
        let expected = json!({
            "a": ["u", "v"], "a.b": [1, 2], "o.x": [1, 2, 3], "f": { "g": "1", "h": "2" }, "k": [2, 1],
            "p": { "lat": 0.0, "lon": 0.0 }, "u": { "v": [3, 1] }, "a.n": 0, "o": 5,
        });
        let given = json!({
            "a": ["v", { "b": 2 }, "u"], "a.b": "1", "o": [{ "x": 3 }, { "x": [2, 1] }, 5], "f": { "h": 2 },
            "f.g": 1, "k": [2, 1], "p": { "lat": 0.0, "lon": 0.0 }, "u": { "v": [3, 1] }, "a.n": 0,
        });
        let outer = json!({ "subobjects": false, "properties": fields });
        for (mapping, wrap) in [(outer.clone(), None), (json!({ "properties": { "z": outer } }), Some("z"))] {
            let mut mapping = mapping;
            mapping["dynamic"] = false.into();
            let wrap = |value: &Value| wrap.map_or(value.clone(), |name| json!({ name: value }));
            let once = rewrite(&mapping, None, &wrap(&given).to_string());
            assert_eq!(once, wrap(&expected), "{mapping}");
            assert_eq!(rewrite(&mapping, None, &once.to_string()), once, "{mapping}");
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
                json!({ "o.a..": "x", "o.": { "p.n.": 1 }, "u.": 2 }),
                json!({ "o": { "a": "x", "p": { "n": 1 } }, "u": 2 }),
            ),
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

    #[test]
    fn nested_objects_stay_apart() {
        let mapping = json!({ "properties": { "a": { "type": "nested", "properties": {
            "n": { "type": "long" },
            "b": { "type": "nested", "properties": { "k": { "type": "keyword" } } },
            "p": { "type": "geo_point", "ignore_malformed": true },
        } } } });
        for (given, expected) in [
            (r#"{"a":[{"n":[3,1]},{"n":2}]}"#, json!({ "a": [{ "n": [1, 3] }, { "n": 2 }] })),
            (r#"{"a":[{"n":1}]}"#, json!({ "a": { "n": 1 } })),
            (
                r#"{"a":[{"b":[{"k":"y"},{"k":["b","a"]}]},{}]}"#,
                json!({ "a": [{ "b": [{ "k": "y" }, { "k": ["a", "b"] }] }, {}] }),
            ),
            (r#"{"a.b.k":"x"}"#, json!({ "a": { "b": { "k": "x" } } })),
            (r#"{"a":[{"p":["no point",null]},{"p":7}]}"#, json!({ "a": [{ "p": "no point" }, { "p": 7 }] })),
            (r#"{"a":[]}"#, json!({})),
        ] {
            assert_eq!(rewrite(&mapping, None, given), expected, "{given}");
            assert_eq!(rewrite(&mapping, Some("none"), given), expected, "{given}");
        }
    }

    #[test]
    fn nested_objects_have_names_with_dots_as_well() {
        let (word, long) = (json!({ "type": "keyword" }), json!({ "type": "long" }));
        let mapping = json!({ "subobjects": false, "properties": {
            "a": { "type": "nested", "subobjects": false, "properties": { "x": word, "x.y": long } },
            "o.a": { "type": "nested", "properties": { "k": word, "n": { "properties": { "m": long } } } },
            "o.b": word,
        } });
        for (given, expected) in [
            (
                json!({ "o": { "a": [{ "k": ["b", "a"], "n": { "m": 2 } }, { "n.m": [3, 1] }], "b": "z" } }),
                json!({ "o.a": [{ "k": ["a", "b"], "n": { "m": 2 } }, { "n": { "m": [1, 3] } }], "o.b": "z" }),
            ),
            (
                json!({ "o.a": { "k": "v" }, "o": { "a": { "k": "w" } } }),
                json!({ "o.a": [{ "k": "w" }, { "k": "v" }] }),
            ),
            (
                json!({ "a": [{ "x": { "y": [2, 1] } }, { "x": "s", "x.y": 3 }] }),
                json!({ "a": [{ "x.y": [1, 2] }, { "x": "s", "x.y": 3 }] }),
            ),
        ] {
            let once = rewrite(&mapping, None, &given.to_string());
            assert_eq!(once, expected, "{given}");
            assert_eq!(rewrite(&mapping, None, &once.to_string()), once, "{given}");
        }
    }
}
