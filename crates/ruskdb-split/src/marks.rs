//! Vectors that the stored source only has a mark for.
//!
//! The text of a vector is most of a document and most of what storing it
//! takes, and as a rule it says no more than the numbers in the index do.
//! Where it can be made of these again to the last byte, the source is stored
//! with a mark in its place. Any other text stays as it was written, vector
//! by vector.
//!
//! ```text
//! \x01 [ way: one letter ] [ number of the nested object, if it has one ] : [ field ] \x01
//! ```
//!
//! The byte cannot be in JSON, so a source with marks is never taken for one
//! without. A mark knows nothing of files: it means the vector that the
//! document, or the object in it with this number, has in the field, wherever
//! merges have brought it.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use ruskdb_common::{Error, Result};
use ruskdb_vector::{Numbers, Way};
use tantivy::directory::{Directory, ManagedDirectory};
use tantivy::schema::Value;
use tantivy::{DocId, TantivyDocument};

use crate::nested::{LEVELS_FILE, LevelsFile, Links};
use crate::vectors::{DocVector, SegmentVectors};
use crate::written::end_of_string;
use crate::{DocMapper, read_error};

const MARK: char = '\u{1}';

/// The source of a document with marks for its vectors: those that it has
/// itself, and those that nested objects in it have.
pub(crate) fn mark<'a>(source: Cow<'a, str>, own: &[DocVector], nested: &[DocVector]) -> Cow<'a, str> {
    let mut sought: BTreeMap<&str, Sought<'_>> = BTreeMap::new();
    for (vectors, is_nested) in [(own, false), (nested, true)] {
        for vector in vectors.iter().filter(|vector| !vector.field.contains(MARK)) {
            let sought =
                sought.entry(&vector.field).or_insert_with(|| Sought { is_nested, vectors: Vec::new() });
            sought.vectors.push(vector);
        }
    }
    if sought.is_empty() {
        return source;
    }
    let left = sought.values().map(|sought| sought.vectors.len()).sum();
    sought.values_mut().for_each(|sought| sought.vectors.reverse());
    let mut walk = Walk { raw: &source, at: 0, sought, left, out: String::new(), copied: 0 };
    walk.value(&mut String::new());
    let Walk { mut out, copied, .. } = walk;
    if copied == 0 {
        return source;
    }
    out.push_str(&source[copied..]);
    out.into()
}

/// The vectors of a field that have not come up in the text yet, the next one
/// last.
struct Sought<'v> {
    is_nested: bool,
    vectors: Vec<&'v DocVector>,
}

/// Goes through JSON to where vectors are.
struct Walk<'a> {
    raw: &'a str,
    at: usize,
    /// By field.
    sought: BTreeMap<&'a str, Sought<'a>>,
    left: usize,
    out: String,
    /// How much of the text is in `out`, or has a mark there.
    copied: usize,
}

impl Walk<'_> {
    /// The next byte that is no space. Nothing once all have been found.
    fn next(&mut self) -> Option<u8> {
        if self.left == 0 {
            return None;
        }
        let rest = self.raw.as_bytes().get(self.at..)?;
        self.at += rest.iter().take_while(|byte| byte.is_ascii_whitespace()).count();
        self.raw.as_bytes().get(self.at).copied()
    }

    /// Goes through a value within which fields are that begin with `path`.
    fn value(&mut self, path: &mut String) {
        match self.next() {
            Some(b'{') => {
                self.at += 1;
                while let Some(byte) = self.next().filter(|byte| matches!(byte, b'"' | b',')) {
                    match byte {
                        b',' => self.at += 1,
                        _ => self.member(path),
                    }
                }
                self.at += 1;
            }
            Some(b'[') => {
                self.at += 1;
                while let Some(byte) = self.next().filter(|byte| *byte != b']') {
                    match byte {
                        b',' => self.at += 1,
                        _ => self.value(path),
                    }
                }
                self.at += 1;
            }
            Some(_) => self.pass(),
            None => {}
        }
    }

    fn member(&mut self, path: &mut String) {
        let end = end_of_string(self.raw.as_bytes(), self.at);
        let key = serde_json::from_str::<Cow<'_, str>>(&self.raw[self.at..end]);
        self.at = end;
        // The colon.
        self.next();
        self.at += 1;
        let Ok(key) = key else { return self.pass() };
        let outer = path.len();
        if !path.is_empty() {
            path.push('.');
        }
        path.push_str(&key);
        if self.sought.contains_key(path.as_str()) {
            self.vector(path);
        } else {
            path.push('.');
            let mut within = self.sought.range::<str, _>((Bound::Included(path.as_str()), Bound::Unbounded));
            let is_around = within.next().is_some_and(|(name, _)| name.starts_with(path.as_str()));
            path.pop();
            if is_around { self.value(path) } else { self.pass() }
        }
        path.truncate(outer);
    }

    /// Leaves a mark for the value that comes next, if it is as good as the
    /// next vector of `field`.
    fn vector(&mut self, field: &str) {
        let is_there = self.next().is_some_and(|byte| byte != b'n');
        let sought = self.sought.get_mut(field).filter(|_| is_there);
        let Some((vector, is_nested)) =
            sought.and_then(|sought| Some((sought.vectors.pop()?, sought.is_nested)))
        else {
            return self.pass();
        };
        self.left -= 1;
        let Some((way, len)) = Way::of(&self.raw[self.at..], &vector.numbers()) else { return self.pass() };
        if self.copied == 0 {
            self.out.reserve(self.raw.len() - len + field.len() + 16);
        }
        let object = if is_nested { vector.object.to_string() } else { String::new() };
        self.out.push_str(&self.raw[self.copied..self.at]);
        self.out.extend([MARK, way.code()]);
        self.out.extend([&object, ":", field]);
        self.out.push(MARK);
        self.at += len;
        self.copied = self.at;
    }

    /// Goes past the next value.
    fn pass(&mut self) {
        if self.next().is_none() {
            return;
        }
        let bytes = self.raw.as_bytes();
        let mut depth = 0;
        while let Some(byte) = bytes.get(self.at) {
            match byte {
                b'"' => self.at = end_of_string(bytes, self.at),
                b'{' | b'[' => {
                    depth += 1;
                    self.at += 1;
                    continue;
                }
                b'}' | b']' => {
                    depth -= 1;
                    self.at += 1;
                }
                _ => {
                    let is_in = |byte: &u8| !matches!(byte, b'"' | b',' | b'{' | b'[' | b'}' | b']');
                    self.at += bytes[self.at..].iter().take_while(|byte| is_in(byte)).count().max(1);
                }
            }
            if depth <= 0 {
                return;
            }
        }
    }
}

/// What a mark stands for.
struct Marked<'a> {
    way: Way,
    /// The number of the nested object that has it.
    object: Option<u32>,
    field: &'a str,
}

impl<'a> Marked<'a> {
    fn read(mark: &'a str) -> Option<Self> {
        let (start, field) = mark.split_once(':')?;
        let mut start = start.chars();
        let way = Way::from_code(start.next()?)?;
        let object = Some(start.as_str()).filter(|object| !object.is_empty());
        Some(Self { way, object: object.map(str::parse).transpose().ok()?, field })
    }
}

/// The vectors of the documents in a segment and of the nested objects in
/// them.
pub struct SourceVectors {
    own: SegmentVectors,
    directory: ManagedDirectory,
    segment: String,
    /// Those of objects, by the number of their level.
    levels: OnceLock<HashMap<usize, OfLevel>>,
}

struct OfLevel {
    /// The way from the documents to the objects.
    links: Vec<Links>,
    vectors: SegmentVectors,
}

impl SourceVectors {
    /// Those of the segment with this uuid. Call from a blocking thread.
    pub fn open(directory: &ManagedDirectory, segment: &str) -> Result<Self> {
        Ok(Self {
            own: SegmentVectors::open(directory, segment)?,
            directory: directory.clone(),
            segment: segment.to_string(),
            levels: OnceLock::new(),
        })
    }

    /// Those that documents have themselves.
    pub fn own(&self) -> &SegmentVectors {
        &self.own
    }

    /// The vector a mark in the source of `doc` stands for.
    fn of(&self, mapper: &DocMapper, doc: DocId, marked: &Marked<'_>) -> Result<Option<Numbers>> {
        let Marked { object, field, .. } = marked;
        let Some(object) = object else {
            return self.own.field(field).map_or(Ok(None), |vectors| vectors.of(doc));
        };
        let levels = match self.levels.get() {
            Some(levels) => levels,
            None => {
                let levels = self.levels_of(mapper)?;
                self.levels.get_or_init(|| levels)
            }
        };
        let level = mapper.levels().iter().position(|level| level.mapper.has_vector(field));
        let Some(OfLevel { links, vectors }) = level.and_then(|level| levels.get(&level)) else {
            return Ok(None);
        };
        let first = |doc: DocId| links.iter().fold(doc, |parent, links| links.first(parent));
        let found = first(doc).saturating_add(*object);
        let vectors = vectors.field(field).filter(|_| found < first(doc.saturating_add(1)));
        vectors.map_or(Ok(None), |vectors| vectors.of(found))
    }

    /// Opens the levels that have vectors.
    fn levels_of(&self, mapper: &DocMapper) -> Result<HashMap<usize, OfLevel>> {
        let read = |path: &Path| self.directory.atomic_read(path).map_err(read_error);
        let file = LevelsFile::parse(&read(Path::new(LEVELS_FILE))?)?;
        let mut levels = HashMap::new();
        for (number, level) in mapper.levels().iter().enumerate() {
            if !level.mapper.has_vectors() {
                continue;
            }
            // From the inside out.
            let mut around = vec![&level.path];
            let mut above = level.above;
            while let Some(level) = above.map(|above| &mapper.levels()[above]) {
                around.push(&level.path);
                above = level.above;
            }
            let (mut segment, mut links) = (Some(self.segment.as_str()), Vec::with_capacity(around.len()));
            for path in around.into_iter().rev() {
                let held = file.levels.iter().find(|held| *held.path == **path);
                segment =
                    held.zip(segment).and_then(|(held, around)| held.segments.get(around)).map(|s| &**s);
                if let Some(segment) = segment {
                    links.push(Links::load(&self.directory, segment)?);
                }
            }
            if let Some(segment) = segment {
                let vectors = SegmentVectors::open(&self.directory, segment)?;
                levels.insert(number, OfLevel { links, vectors });
            }
        }
        Ok(levels)
    }
}

impl DocMapper {
    /// The source of `doc`, of which `stored` is what is stored, if it is
    /// kept. Vectors that there are only marks for are as they were written
    /// if they are `wanted`, and `null` if not. They are read from what
    /// `open` gives, which is asked once if at all.
    pub fn source_of<'a>(
        &self,
        stored: &'a TantivyDocument,
        doc: DocId,
        wanted: impl Fn(&str) -> bool,
        open: impl FnOnce() -> Result<Arc<SourceVectors>>,
    ) -> Result<Option<Cow<'a, str>>> {
        let text = stored.get_first(self.source_field()).and_then(|value| value.as_str());
        let Some(text) = text.filter(|text| !text.is_empty()) else { return Ok(None) };
        if !text.contains(MARK) {
            return Ok(Some(text.into()));
        }
        let corrupt = |what: &str| Error::Index(format!("a source without its vector: {what}"));
        let (mut open, mut vectors) = (Some(open), None);
        let mut out = String::with_capacity(text.len() + 64);
        for (at, part) in text.split(MARK).enumerate() {
            if at % 2 == 0 {
                out.push_str(part);
                continue;
            }
            let marked = Marked::read(part).ok_or_else(|| corrupt("unknown mark"))?;
            if !wanted(marked.field) {
                out.push_str("null");
                continue;
            }
            if let Some(open) = open.take() {
                vectors = Some(open()?);
            }
            let vectors = vectors.as_ref().ok_or_else(|| corrupt(marked.field))?;
            let numbers = vectors.of(self, doc, &marked)?.ok_or_else(|| corrupt(marked.field))?;
            marked.way.write(&numbers, &mut out);
        }
        Ok(Some(out.into()))
    }

    /// Whether other fields take their values from the text of this field of
    /// vectors, so that it matters though nobody has asked for the vector.
    pub fn is_shared(&self, vector: &str) -> bool {
        let of_objects = self.levels().iter().map(|level| &level.mapper);
        let mut all = of_objects.flat_map(|mapper| mapper.given_vectors()).chain(self.given_vectors());
        all.any(|field| *field.name == *vector && (field.is_copied() || self.is_hidden(vector)))
    }

    pub(crate) fn has_vectors(&self) -> bool {
        !self.given_vectors().is_empty()
    }

    fn has_vector(&self, name: &str) -> bool {
        self.given_vectors().iter().any(|field| *field.name == *name)
    }
}

#[cfg(test)]
mod tests {
    use ruskdb_vector::{Element, Similarity, Space};

    use super::*;

    fn vector(field: &str, object: u32, floats: &[f32]) -> DocVector {
        let space = Space { element: Element::Float, similarity: Similarity::L2Norm, dims: floats.len() };
        let vector = space.encode(&Numbers::Floats(floats.to_vec())).unwrap();
        DocVector { field: field.into(), space, vector, object, keeps_length: true }
    }

    #[test]
    fn marks_are_where_the_vectors_were() {
        let (own, nested) = (
            [vector("v", 0, &[0.5, 1.0]), vector("o.p.w", 0, &[0.1])],
            [vector("n.v", 0, &[1.5]), vector("n.v", 1, &[2.5]), vector("n.v", 2, &[3.5])],
        );
        for (source, marked) in [
            (r#"{"v":[0.5,1.0]}"#, "{\"v\":\u{1}a:v\u{1}}"),
            (
                r#" { "a" : "\"v\":[0.5,1.0]", "v" : [0.5, 1.0] , "b":[1,{"v":[0.5,1.0]}]}"#,
                " { \"a\" : \"\\\"v\\\":[0.5,1.0]\", \"v\" : \u{1}i:v\u{1} , \"b\":[1,{\"v\":[0.5,1.0]}]}",
            ),
            // Each vector for itself.
            (
                r#"{"v":[0.50,1.0],"o":{"p":{"w":[0.1]}}}"#,
                "{\"v\":[0.50,1.0],\"o\":{\"p\":{\"w\":\u{1}a:o.p.w\u{1}}}}",
            ),
            (
                r#"{"o-":{"p.w":[0.1]},"o":[1,[{"p.w":[0.1]}]]}"#,
                "{\"o-\":{\"p.w\":[0.1]},\"o\":[1,[{\"p.w\":\u{1}a:o.p.w\u{1}}]]}",
            ),
            (
                r#"{"\u0076":[0.5,1.0],"o.p":{"w":[0.10]}}"#,
                "{\"\\u0076\":\u{1}a:v\u{1},\"o.p\":{\"w\":[0.10]}}",
            ),
            // The first object has none in the text, or none that is one.
            (
                r#"{"n":[{"v":null},{"v":[1.5]},{"x":{}},{"v":[2.50]},{"v":[3.5],"y":""}],"z":1}"#,
                "{\"n\":[{\"v\":null},{\"v\":\u{1}a0:n.v\u{1}},{\"x\":{}},{\"v\":[2.50]},{\"v\":\u{1}a2:n.v\u{1},\"y\":\"\"}],\"z\":1}",
            ),
            (r#"{"n.v":[1.5]}"#, "{\"n.v\":\u{1}a0:n.v\u{1}}"),
            // Another order than that of the objects.
            (r#"{"n":[{"v":[2.5]},{"v":[1.5]}]}"#, r#"{"n":[{"v":[2.5]},{"v":[1.5]}]}"#),
            (r#"{"v":"PwAAAD+AAAA=","v":[0.5,1.0]}"#, "{\"v\":\u{1}B:v\u{1},\"v\":[0.5,1.0]}"),
            (r#"{"w":[0.5,1.0],"o":{"p":[[],{}, 7]}}"#, r#"{"w":[0.5,1.0],"o":{"p":[[],{}, 7]}}"#),
            ("{}", "{}"),
        ] {
            assert_eq!(mark(source.into(), &own, &nested), marked, "{source}");
        }
        // Whatever comes, it ends.
        for broken in [
            "",
            "{",
            "{\"v",
            "{\"v\"",
            "{\"v\":",
            "{\"v\":[0.5,1.0",
            "{\"n\":[{\"v\":[",
            "{\"n\":[[[",
            "]",
            "{\"a\":]",
        ] {
            assert_eq!(mark(broken.into(), &own, &nested), broken);
        }
    }

    #[test]
    fn a_field_may_have_any_name() {
        for name in ["\u{1}", "a\u{1}b", "ü:1", "a\"b"] {
            let source = format!("{{{}:[0.5]}}", serde_json::to_string(name).unwrap());
            let marked = mark(source.as_str().into(), &[vector(name, 0, &[0.5])], &[]);
            let known = marked.split(MARK).nth(1).map(|mark| Marked::read(mark).unwrap().field);
            assert_eq!(known, (!name.contains(MARK)).then_some(name));
        }
    }
}
