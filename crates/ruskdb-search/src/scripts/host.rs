//! The documents of a segment as scripts see them.

use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use ruskdb_common::{Error, Mapping};
use ruskdb_geo::Point;
use ruskdb_script::{Column, FieldKind, Host, Refusal, Script, Values};
use ruskdb_split::{
    ConstantField, DocMapper, DocNumbers, ID_FIELD, MappedField, ROUTING_FIELD, Scalar, SegmentNumbers,
    SegmentVectors, SourceVectors, as_precise, ip_text, metadata, read_error,
};
use ruskdb_vector::{Element, Numbers};
use serde_json::Value;
use tantivy::schema::Value as _;
use tantivy::store::StoreReader;
use tantivy::{DateTime, DocId, SegmentReader, TantivyDocument};

use super::Splits;
use super::computed::{Chain, MAX_CHAIN, Reader};
use super::given::Given;
use super::numbers::{Numbers as DocsNumbers, SEQ_NO, VERSION};
use crate::fetch::{Held as Stored, Values as Opened, stored_values};
use crate::knn::{Read, VectorReader};
use crate::nested::given::Given as Objects;
use crate::query::mishap::Mishap;
use crate::ranking::Held;
use crate::texts::Texts;

/// Blocks of stored documents a script has at hand.
const STORE_BLOCKS: usize = 2;
/// Words of a column a script has at hand, and the longest of them. Finding
/// one in the dictionary takes far longer than looking at it.
const MAX_WORDS: usize = 1024;
const MAX_WORD_LEN: usize = 256;

const OVER: &str = "the work on the request is over";

/// The name of a column and how it is held.
type InColumn<'a> = (Cow<'a, str>, Held);

/// What scripts can name in an index.
pub(crate) struct Fields {
    pub mapper: Arc<DocMapper>,
    pub index: Arc<str>,
    /// The number of the nested objects these are of. `None` for documents.
    pub level: Option<usize>,
    /// What knows the fields of the documents and of all nested objects.
    whole: Arc<DocMapper>,
    pub numbers: Arc<DocsNumbers>,
    pub copies: Arc<Copies>,
}

/// The fields whose values are copied to another, by that one.
#[derive(Default)]
pub(crate) struct Copies(BTreeMap<String, Vec<String>>);

impl Copies {
    pub fn of(mapping: &Mapping) -> Self {
        let mut copies: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for leaf in mapping.leaves() {
            let targets = leaf.field.options.get("copy_to").and_then(Value::as_array);
            for target in targets.into_iter().flatten().filter_map(Value::as_str) {
                copies.entry(target.to_string()).or_default().push(leaf.path.clone());
            }
        }
        Self(copies)
    }
}

impl fmt::Debug for Fields {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fields({})", self.index)
    }
}

impl Fields {
    pub fn new(
        mapper: Arc<DocMapper>,
        index: Arc<str>,
        level: Option<usize>,
        whole: Arc<DocMapper>,
        numbers: Arc<DocsNumbers>,
        copies: Arc<Copies>,
    ) -> Self {
        Self { mapper, index, level, whole, numbers, copies }
    }

    /// The fields whose values are copied to this one.
    pub fn copied_to(&self, name: &str) -> impl Iterator<Item = &str> {
        self.copies.0.get(name).into_iter().flatten().map(String::as_str)
    }

    /// Says what a script will need, by the names that are written in it.
    pub(super) fn announce(&self, script: &Script, mishap: &Mishap) {
        mishap.expect_scripts();
        if self.leads_to_numbers(script, MAX_CHAIN) {
            mishap.expect_numbers();
        }
    }

    fn leads_to_numbers(&self, script: &Script, depth: usize) -> bool {
        // Not only names of fields count: `randomScore(1, '_seq_no')`.
        if [VERSION, SEQ_NO].iter().any(|name| script.source().contains(name)) {
            return true;
        }
        depth > 0
            && script.fields().any(|name| {
                let runtime = self.mapper.mapped(name).and_then(|field| field.runtime.as_ref());
                let inner = runtime.and_then(|runtime| runtime.script.as_ref());
                inner.is_some_and(|inner| self.leads_to_numbers(&inner.script, depth - 1))
            })
    }

    /// The documents and all nested objects.
    fn everywhere(&self) -> impl Iterator<Item = &DocMapper> {
        let nested = self.whole.levels().iter().map(|level| &*level.mapper);
        std::iter::once(&*self.whole).chain(nested)
    }

    /// A field of these, or one that only others have.
    pub(crate) fn mapped(&self, name: &str) -> Option<&MappedField> {
        self.mapper.mapped(name).or_else(|| self.everywhere().find_map(|mapper| mapper.mapped(name)))
    }

    /// The column of a field and how it is held, unless it is a vector, and
    /// what scripts take it for, or why its values cannot be read document by
    /// document.
    pub(crate) fn find<'a>(
        &'a self,
        name: &'a str,
    ) -> Result<Option<(Option<InColumn<'a>>, FieldKind)>, String> {
        if matches!(name, VERSION | SEQ_NO) {
            return Ok(Some((Some((name.into(), Held::Long)), FieldKind::Long)));
        }
        // There is no column of a field that only others have, and so there
        // are no values.
        let own = self.mapper.vector(name);
        if let Some(field) = own.or_else(|| self.everywhere().find_map(|mapper| mapper.vector(name))) {
            let kind = match field.vector.element {
                Element::Float | Element::Bfloat16 => FieldKind::DenseVector,
                Element::Byte => FieldKind::ByteVector,
                Element::Bit => FieldKind::BitVector,
            };
            return Ok(Some((own.is_none().then(|| (name.into(), Held::Long)), kind)));
        }
        if self.mapper.constant(name).is_some() {
            // Without a value there is no such column, and nothing to read.
            return Ok(Some((Some((name.into(), Held::Text)), FieldKind::Keyword)));
        }
        if let Some(kind) = self.mapper.special(name) {
            return Err(crate::fetch::no_column(name, kind));
        }
        let elsewhere = || self.mapped(name).map(|field| (field, field.column()));
        match self.mapper.holder(name).or_else(elsewhere) {
            Some((field, column)) => {
                let kind = field.seen_by_scripts(&self.index)?;
                Ok(Held::of(field).map(|held| (Some((column, held)), kind)))
            }
            None => Ok(metadata(name)?.map(|kind| (Some((name.into(), Held::Text)), kind))),
        }
    }
}

/// A field a script has named.
struct Named {
    name: Box<str>,
    /// The name to open its column by and how that is held. None for vectors,
    /// which are not in a column.
    held: Option<(Box<str>, Held)>,
    kind: FieldKind,
    /// What it is for every document, if that is known.
    same: Option<Box<str>>,
    /// Opened once a value is asked for.
    column: OnceCell<Opened>,
    vectors: OnceCell<Option<RefCell<VectorReader>>>,
    words: RefCell<HashMap<u64, Rc<str>>>,
    /// Makes the values if they are in no column.
    computed: Option<RefCell<Reader>>,
    numbers: Option<SegmentNumbers>,
    /// Its number among those that are read from the source.
    given: Option<usize>,
}

pub(super) struct Documents {
    fields: Arc<Fields>,
    /// None to find out only what the mapping says.
    segment: Option<SegmentReader>,
    splits: Splits,
    /// Whether `params._source` is there.
    has_source: bool,
    mishap: Mishap,
    /// Whom the script runs for.
    chain: Chain,
    named: RefCell<Vec<Rc<Named>>>,
    left_out: RefCell<HashMap<Box<str>, Option<VectorReader>>>,
    source_vectors: RefCell<Option<Arc<SourceVectors>>>,
    store: OnceCell<StoreReader>,
    /// Instead of that for nested objects.
    objects: OnceCell<RefCell<Objects>>,
    given: RefCell<Given>,
}

/// `values` in ascending order. Most documents have one.
fn each<T>(
    mut values: impl Iterator<Item = T>,
    mut push: impl FnMut(T),
    order: impl Fn(&T, &T) -> std::cmp::Ordering,
) {
    let (Some(first), second) = (values.next(), values.next()) else { return };
    let Some(second) = second else { return push(first) };
    let mut all: Vec<T> = [first, second].into_iter().chain(values).collect();
    all.sort_unstable_by(order);
    all.into_iter().for_each(push);
}

/// The same for what is held only once by a document.
fn each_once<T: Ord>(values: impl Iterator<Item = T>, mut push: impl FnMut(&T)) {
    let mut last: Option<T> = None;
    each(
        values,
        |value| {
            if last.as_ref() != Some(&value) {
                push(&value);
                last = Some(value);
            }
        },
        Ord::cmp,
    );
}

impl Documents {
    pub fn new(
        fields: Arc<Fields>,
        segment: Option<SegmentReader>,
        splits: Splits,
        has_source: bool,
        mishap: Mishap,
        chain: Chain,
    ) -> Self {
        let (named, left_out) = (RefCell::default(), RefCell::default());
        let (store, objects) = (OnceCell::new(), OnceCell::new());
        Self {
            fields,
            segment,
            splits,
            has_source,
            mishap,
            chain,
            named,
            left_out,
            source_vectors: RefCell::default(),
            store,
            objects,
            given: RefCell::default(),
        }
    }

    /// What cannot be read is not the fault of the script.
    fn unreadable(&self, error: Error) -> String {
        let why = error.to_string();
        self.mishap.unreadable(error);
        why
    }

    fn opened<'a>(&self, named: &'a Named) -> Result<&'a Opened, String> {
        if let Some(column) = named.column.get() {
            return Ok(column);
        }
        let column = match (&self.segment, &named.held) {
            (Some(segment), Some((name, held))) => {
                Opened::open(segment, name, *held).map_err(|e| self.unreadable(e))?
            }
            _ => Opened::None,
        };
        Ok(named.column.get_or_init(|| column))
    }

    /// What makes the values of a runtime field.
    fn computed(&self, name: &str) -> Result<Option<RefCell<Reader>>, String> {
        let (Some(segment), Some(field)) = (&self.segment, self.fields.mapper.mapped(name)) else {
            return Ok(None);
        };
        if field.runtime.is_none() {
            return Ok(None);
        }
        let chain = self.chain.to(name)?;
        let (fields, splits) = (&self.fields, &self.splits);
        Ok(Some(RefCell::new(Reader::new(fields, field, segment, splits, &self.mishap, chain, true))))
    }

    /// Where the version or the sequence number of a document is found.
    fn numbers(&self, name: &str) -> Result<Option<SegmentNumbers>, String> {
        let Some(segment) = self.segment.as_ref().filter(|_| [VERSION, SEQ_NO].contains(&name)) else {
            return Ok(None);
        };
        if self.fields.level.is_some() {
            return Err(format!("the field [{name}] cannot be read for nested objects yet"));
        }
        if name == SEQ_NO {
            self.fields.mapper.check_seq_no().map_err(|why| why.reason)?;
        }
        let numbers = self.fields.numbers.of(segment).ok_or_else(|| {
            format!("the field [{name}] can only be read by scripts that have its name written in them")
        })?;
        numbers.of(segment).map(Some).map_err(|error| self.unreadable(error))
    }

    fn vectors(&self, field: &str) -> ruskdb_common::Result<Option<VectorReader>> {
        let Some(segment) = &self.segment else { return Ok(None) };
        let id = segment.segment_id();
        let searcher = match self.fields.level {
            None => self.splits.with(id)?,
            Some(level) => self.splits.of_level(level, id)?,
        };
        let vectors = SegmentVectors::open(searcher.index().directory(), &id.uuid_string())?;
        vectors.field(self.fields.mapper.own_name(field)).cloned().map(VectorReader::new).transpose()
    }

    fn vector(&self, named: &Named, doc: DocId) -> ruskdb_common::Result<Option<Read>> {
        let vectors = match named.vectors.get() {
            Some(vectors) => vectors,
            None => {
                let vectors = self.vectors(&named.name)?.map(RefCell::new);
                named.vectors.get_or_init(|| vectors)
            }
        };
        vectors.as_ref().map_or(Ok(None), |vectors| vectors.borrow_mut().of(doc))
    }

    /// The vector a document has in a field that the source leaves out.
    fn left_out(&self, field: &str, doc: DocId) -> ruskdb_common::Result<Option<Numbers>> {
        let mut readers = self.left_out.borrow_mut();
        let reader = match readers.entry(field.into()) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(free) => free.insert(self.vectors(field)?),
        };
        let vector = reader.as_mut().map_or(Ok(None), |vectors| vectors.of(doc))?;
        Ok(vector.map(|vector| vector.numbers))
    }

    /// None if there are no documents. One may take as long to read as
    /// thousands of others, so this looks at the time before each.
    fn document(&self, doc: DocId) -> Result<Option<TantivyDocument>, String> {
        let Some(segment) = &self.segment else { return Ok(None) };
        if self.mishap.is_due() {
            return Err(OVER.into());
        }
        let store = match self.store.get() {
            Some(store) => store,
            None => {
                let store = segment.get_store_reader(STORE_BLOCKS);
                let store = store.map_err(|error| self.unreadable(read_error(error)))?;
                self.store.get_or_init(|| store)
            }
        };
        store.get(doc).map(Some).map_err(|error| self.unreadable(read_error(error)))
    }

    /// The source of a document, without its vectors unless it is to be
    /// `whole`.
    fn source_of<'a>(
        &self,
        stored: &'a TantivyDocument,
        doc: DocId,
        whole: bool,
    ) -> Result<Option<Cow<'a, str>>, String> {
        let mapper = &self.fields.mapper;
        let open = || {
            let id = self.segment.as_ref().map(SegmentReader::segment_id).ok_or_else(Splits::unknown)?;
            self.splits.vectors(id, &mut self.source_vectors.borrow_mut())
        };
        let source = mapper.source_of(stored, doc, |name| whole || mapper.is_shared(name), open);
        source.map_err(|error| self.unreadable(error))
    }

    /// A nested object as it was given, but for its vectors if it is not to
    /// be `whole`. This looks at the time, too.
    fn object(&self, level: usize, object: DocId, whole: bool) -> Result<Option<String>, String> {
        let Some(segment) = &self.segment else { return Ok(None) };
        if self.mishap.is_due() {
            return Err(OVER.into());
        }
        let objects = match self.objects.get() {
            Some(objects) => objects,
            None => {
                let objects = self.splits.given(level, segment.segment_id());
                let objects = objects.map_err(|error| self.unreadable(error))?;
                self.objects.get_or_init(|| RefCell::new(objects))
            }
        };
        let object = objects.borrow_mut().of(object, whole).map_err(|error| self.unreadable(error))?;
        Ok(Some(object.to_string()))
    }

    /// The values of a field that are read from the source.
    fn read_given(&self, field: usize, doc: DocId) -> Result<Rc<[Scalar]>, String> {
        let mut given = self.given.borrow_mut();
        if let Some(values) = given.of(doc, field) {
            return Ok(values);
        }
        if let Some(level) = self.fields.level {
            let Some(object) = self.object(level, doc, false)? else { return Ok(Rc::default()) };
            given.read(doc, &Stored::new(Some(&object), None), &self.fields);
        } else {
            let Some(stored) = self.document(doc)? else { return Ok(Rc::default()) };
            let mapper = &self.fields.mapper;
            let source = self.source_of(&stored, doc, false)?;
            let held = Stored::new(source.as_deref(), mapper.held_apart(&stored));
            given.read(doc, &held, &self.fields);
        }
        Ok(given.of(doc, field).unwrap_or_default())
    }

    fn word(&self, named: &Named, column: &Texts, code: u64) -> Result<Rc<str>, String> {
        if let Some(word) = named.words.borrow().get(&code) {
            return Ok(word.clone());
        }
        let word: Rc<str> = column.text(code).map_err(|error| self.unreadable(error))?.into();
        let mut words = named.words.borrow_mut();
        if words.len() >= MAX_WORDS {
            words.clear();
        }
        if word.len() <= MAX_WORD_LEN {
            words.insert(code, word.clone());
        }
        Ok(word)
    }
}

impl Host for Documents {
    fn column(&self, name: &str) -> Result<Option<Column>, String> {
        let mut all = self.named.borrow_mut();
        let is_known = |named: &Rc<Named>| &*named.name == name && named.given.is_none();
        if let Some(id) = all.iter().position(is_known) {
            return Ok(Some(Column { id, kind: all[id].kind }));
        }
        let Some((held, kind)) = self.fields.find(name)? else { return Ok(None) };
        let held = held.map(|(column, held)| (column.into(), held));
        let same = match name {
            "_index" => Some(&*self.fields.index),
            _ => self.fields.mapper.constant(name).and_then(ConstantField::value),
        };
        let same = same.map(Into::into);
        let (computed, numbers) = (self.computed(name)?, self.numbers(name)?);
        let (column, vectors, words) = (OnceCell::new(), OnceCell::new(), RefCell::default());
        let name = name.into();
        let named = Named { name, held, kind, same, column, vectors, words, computed, numbers, given: None };
        all.push(Rc::new(named));
        Ok(Some(Column { id: all.len() - 1, kind }))
    }

    fn given(&self, name: &str) -> Result<Option<Column>, String> {
        let field = self.fields.mapped(name);
        let Some(kind) = field.and_then(MappedField::given_to_scripts) else { return self.column(name) };
        let mut all = self.named.borrow_mut();
        let is_known = |named: &Rc<Named>| &*named.name == name && named.given.is_some();
        let id = all.iter().position(is_known).unwrap_or_else(|| {
            all.push(Rc::new(Named {
                name: name.into(),
                held: None,
                kind,
                same: None,
                column: OnceCell::new(),
                vectors: OnceCell::new(),
                words: RefCell::default(),
                computed: None,
                numbers: None,
                given: Some(self.given.borrow_mut().add(name)),
            }));
            all.len() - 1
        });
        Ok(Some(Column { id, kind }))
    }

    fn read(&self, column: usize, doc: DocId, out: &mut Values) -> Result<(), Refusal> {
        let named = self.named.borrow()[column].clone();
        if let Some(same) = &named.same {
            out.push_str(same);
            return Ok(());
        }
        if let Some(field) = named.given {
            self.read_given(field, doc)?.iter().for_each(|value| value.give(named.kind, out));
            return Ok(());
        }
        if let Some(computed) = &named.computed {
            let values = computed.borrow_mut().attempt(doc);
            let over = || Err(Refusal::Because(OVER.into()));
            values.unwrap_or_else(over)?.iter().for_each(|value| value.give(named.kind, out));
            return Ok(());
        }
        if let Some(numbers) = &named.numbers {
            let DocNumbers { version, seq_no } = numbers.get(doc);
            out.push_long(if &*named.name == VERSION { version } else { seq_no } as i64);
            return Ok(());
        }
        if named.held.is_none() {
            let vector = self.vector(&named, doc).map_err(|error| self.unreadable(error))?;
            if let Some(Read { numbers, length }) = vector {
                let numbers = match numbers {
                    Numbers::Floats(floats) => floats,
                    Numbers::Bytes(bytes) => bytes.into_iter().map(f32::from).collect(),
                };
                out.push_vector(&numbers, length);
            }
            return Ok(());
        }
        match self.opened(&named)? {
            Opened::None | Opened::Spans(_) => {}
            Opened::Long(column) => each(column.values_for_doc(doc), |n| out.push_long(n), Ord::cmp),
            Opened::Unsigned(column) => {
                each(column.values_for_doc(doc), |n| out.push_long(n as i64), Ord::cmp)
            }
            Opened::Boolean(column) => each(column.values_for_doc(doc), |b| out.push_bool(b), Ord::cmp),
            Opened::Date(column, _) => {
                let counts = column.values_for_doc(doc).map(DateTime::into_timestamp_nanos);
                let old = matches!(named.held, Some((_, Held::OldMillis)));
                let unit = if old { 1_000_000 } else { 1 };
                each(counts, |count| out.push_long(count.div_euclid(unit)), Ord::cmp);
            }
            Opened::Double(column) => {
                each(
                    column.values_for_doc(doc),
                    |n| out.push_double(as_precise(n, named.kind)),
                    f64::total_cmp,
                );
            }
            Opened::Points(column) => {
                let push = |held| {
                    let point = Point::of_held(held);
                    out.push_point(point.lat, point.lon);
                };
                each(column.values_for_doc(doc), push, Ord::cmp);
            }
            Opened::Ip(column) => each_once(column.values_for_doc(doc), |ip| out.push_str(&ip_text(*ip))),
            Opened::Text(column) => {
                let mut read = Ok(());
                each_once(column.codes(doc), |code| match (&read, self.word(&named, column, *code)) {
                    (Ok(()), Ok(word)) => out.push_str(&word),
                    (Ok(()), Err(why)) => read = Err(why),
                    _ => {}
                });
                read?;
            }
            Opened::Bytes(column) => {
                let mut read = Ok(());
                each_once(column.term_ords(doc), |ord| {
                    let mut bytes = Vec::new();
                    match column.ord_to_bytes(*ord, &mut bytes) {
                        Ok(_) => out.push_bytes(&bytes),
                        Err(error) => read = Err(self.unreadable(read_error(error))),
                    }
                });
                read?;
            }
        }
        Ok(())
    }

    fn stored(&self, field: &str, doc: DocId) -> Option<Vec<Value>> {
        let mapper = &self.fields.mapper;
        if field == ROUTING_FIELD {
            let segment = self.segment.as_ref()?;
            let column = segment.fast_fields().str(field).ok().flatten()?;
            let mut text = String::new();
            let found = column.term_ords(doc).next().filter(|ord| column.ord_to_str(*ord, &mut text).is_ok());
            return found.map(|_| vec![text.into()]);
        }
        let stored = self.document(doc).ok()??;
        if field == ID_FIELD {
            let id = stored.get_first(mapper.id_field())?.as_str()?;
            return Some(vec![id.into()]);
        }
        let field = mapper.mapped(field).filter(|field| field.stored)?;
        let source = self.source_of(&stored, doc, false).ok()?;
        let held = Stored::new(source.as_deref(), mapper.held_apart(&stored));
        Some(stored_values(field, &held))
    }

    fn source(&self, doc: DocId) -> Result<Option<Cow<'_, str>>, String> {
        if !self.has_source {
            return Ok(None);
        }
        if let Some(level) = self.fields.level {
            return Ok(self.object(level, doc, true)?.map(Cow::Owned));
        }
        let Some(stored) = self.document(doc)? else { return Ok(None) };
        // Where it is not kept there is an empty one.
        let mapper = &self.fields.mapper;
        let source = self.source_of(&stored, doc, true)?.unwrap_or("{}".into());
        let vector = |name: &str| self.left_out(name, doc);
        let source = mapper.put_back(&source, mapper.held_apart(&stored), mapper.left_out(), vector);
        let source = source.map_err(|error| self.unreadable(error))?;
        Ok(Some(Cow::Owned(source.into_owned())))
    }

    /// By the format of the field that the script runs for.
    fn parse_date(&self, text: &str) -> Result<i64, String> {
        let field = self.chain.last().and_then(|name| self.fields.mapper.mapped(name));
        field.map_or_else(
            || Err(format!("failed to parse date [{text}]")),
            |field| field.reading().millis(text),
        )
    }

    /// As Java hashes the name of an index, with room for the number of a
    /// shard, which is always 0.
    fn salt(&self) -> i32 {
        let units = self.fields.index.encode_utf16();
        let name = units.fold(0i32, |hash, unit| hash.wrapping_mul(31).wrapping_add(i32::from(unit)));
        name << 10
    }

    /// Only for telling documents of different segments apart, so any number
    /// will do that is not the same for two segments.
    fn first_doc(&self) -> u32 {
        let id = self.segment.as_ref().map(|segment| segment.segment_id().uuid_string());
        id.unwrap_or_default()
            .bytes()
            .fold(0, |hash: u32, byte| hash.wrapping_mul(31).wrapping_add(byte.into()))
    }
}
