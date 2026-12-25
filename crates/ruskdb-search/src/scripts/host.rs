//! The documents of a segment as scripts see them.

use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use ruskdb_common::{Error, FieldType, Kind, Problem};
use ruskdb_script::{Column, FieldKind, Host, Refusal, Script, Values};
use ruskdb_split::{
    DocMapper, DocNumbers, ID_FIELD, IGNORED_FIELD, MappedField, ROUTING_FIELD, Scalar, SegmentNumbers,
    ip_text, read_error, to_half,
};
use serde_json::Value;
use tantivy::columnar::StrColumn;
use tantivy::schema::Value as _;
use tantivy::store::StoreReader;
use tantivy::{DateTime, DocId, SegmentReader, TantivyDocument};

use super::computed::{Chain, MAX_CHAIN, Reader};
use super::numbers::{Numbers, SEQ_NO, VERSION};
use crate::fetch::{Held as Stored, Values as Opened, stored_values};
use crate::query::mishap::Mishap;
use crate::ranking::Held;

/// Blocks of stored documents a script has at hand.
const STORE_BLOCKS: usize = 2;
/// Words of a column a script has at hand, and the longest of them. Finding
/// one in the dictionary takes far longer than looking at it.
const MAX_WORDS: usize = 1024;
const MAX_WORD_LEN: usize = 256;

/// What scripts can name in an index.
pub(crate) struct Fields {
    pub mapper: Arc<DocMapper>,
    pub index: Arc<str>,
    pub numbers: Numbers,
}

impl Fields {
    pub fn new(mapper: Arc<DocMapper>, index: Arc<str>) -> Self {
        Self { mapper, index, numbers: Numbers::default() }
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

    /// How a field is held and what scripts take it for, or why its values
    /// cannot be read document by document.
    fn find(&self, name: &str) -> Result<Option<(Held, FieldKind)>, String> {
        match name {
            "_index" | IGNORED_FIELD => return Ok(Some((Held::Text, FieldKind::Keyword))),
            ID_FIELD => {
                return Err(
                    "Fielddata access on the _id field is disallowed, you can re-enable it by updating \
                            the dynamic cluster setting: indices.id_field_data.enabled"
                        .into(),
                );
            }
            ROUTING_FIELD | "_source" | "_field_names" => {
                return Err(format!("Fielddata is not supported on field [{name}] of type [{name}]"));
            }
            VERSION | SEQ_NO => return Ok(Some((Held::Long, FieldKind::Long))),
            _ => {}
        }
        let Some(field) = self.mapper.mapped(name) else { return Ok(None) };
        match Held::of(field.kind).filter(|_| field.fast) {
            Some(held) => match kind_of(field) {
                Some(kind) => Ok(Some((held, kind))),
                None => Err(format!("the range field [{name}] cannot be read by scripts yet")),
            },
            None if field.field_type == FieldType::Text => Err(format!(
                "Fielddata is disabled on [{name}] in [{}]. Text fields are not optimised for operations that \
                 require per-document field data like aggregations and sorting, so these operations are disabled \
                 by default. Please use a keyword field instead. Alternatively, set fielddata=true on [{name}] in \
                 order to load field data by uninverting the inverted index. Note that this can use significant \
                 memory.",
                self.index
            )),
            None => Err(format!(
                "Can't load fielddata on [{name}] because fielddata is unsupported on fields of type [{}]. Use \
                 doc values instead.",
                field.kind.name()
            )),
        }
    }
}

fn kind_of(field: &MappedField) -> Option<FieldKind> {
    Some(match field.kind {
        Kind::Integer | Kind::TokenCount => FieldKind::Integer,
        Kind::Short => FieldKind::Short,
        Kind::Byte => FieldKind::Byte,
        Kind::Float => FieldKind::Float,
        Kind::HalfFloat => FieldKind::HalfFloat,
        Kind::ScaledFloat => FieldKind::ScaledFloat,
        Kind::DateNanos => FieldKind::DateNanos,
        _ => match field.field_type {
            FieldType::Long => FieldKind::Long,
            FieldType::UnsignedLong => FieldKind::UnsignedLong,
            FieldType::Double => FieldKind::Double,
            FieldType::Boolean => FieldKind::Boolean,
            FieldType::Date => FieldKind::Date,
            FieldType::Ip => FieldKind::Ip,
            FieldType::Binary => FieldKind::Binary,
            FieldType::Text | FieldType::Keyword => FieldKind::Keyword,
            FieldType::Range => return None,
        },
    })
}

/// A field a script has named.
struct Named {
    name: Box<str>,
    held: Held,
    kind: FieldKind,
    /// Opened once a value is asked for.
    column: OnceCell<Opened>,
    words: RefCell<HashMap<u64, Rc<str>>>,
    /// Makes the values if they are in no column.
    computed: Option<RefCell<Reader>>,
    numbers: Option<SegmentNumbers>,
}

pub(super) struct Documents {
    fields: Arc<Fields>,
    /// None to find out only what the mapping says.
    segment: Option<SegmentReader>,
    /// Whether `params._source` is there.
    has_source: bool,
    mishap: Mishap,
    /// Whom the script runs for.
    chain: Chain,
    named: RefCell<Vec<Rc<Named>>>,
    store: OnceCell<StoreReader>,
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

/// The value of a runtime field as scripts see it.
fn push(value: &Scalar, out: &mut Values) {
    match value {
        Scalar::Text(text) => out.push_str(text),
        Scalar::Long(n) => out.push_long(*n),
        Scalar::UnsignedLong(n) => out.push_long(*n as i64),
        Scalar::Double(n) => out.push_double(*n),
        Scalar::Boolean(flag) => out.push_bool(*flag),
        Scalar::Date(nanos) => out.push_long(nanos.div_euclid(1_000_000)),
        Scalar::Ip(ip) => out.push_str(&ip_text(*ip)),
        Scalar::Binary(bytes) => out.push_bytes(bytes),
        // No runtime field has them.
        Scalar::Range(_) => {}
    }
}

impl Documents {
    pub fn new(
        fields: Arc<Fields>,
        segment: Option<SegmentReader>,
        has_source: bool,
        mishap: Mishap,
        chain: Chain,
    ) -> Self {
        let (named, store) = (RefCell::default(), OnceCell::new());
        Self { fields, segment, has_source, mishap, chain, named, store }
    }

    /// What cannot be read is not the fault of the script.
    fn unreadable(&self, error: Error) -> String {
        let why = error.to_string();
        self.mishap.set(match error {
            Error::Problem(problem) => *problem,
            _ => Problem::new(500, "exception", why.clone()),
        });
        why
    }

    fn opened<'a>(&self, named: &'a Named) -> Result<&'a Opened, String> {
        if let Some(column) = named.column.get() {
            return Ok(column);
        }
        let column = match &self.segment {
            Some(segment) => {
                Opened::open(segment, &named.name, named.held).map_err(|e| self.unreadable(e))?
            }
            None => Opened::None,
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
        Ok(Some(RefCell::new(Reader::new(&self.fields, field, segment, &self.mishap, chain, true))))
    }

    /// Where the version or the sequence number of a document is found.
    fn numbers(&self, name: &str) -> Result<Option<SegmentNumbers>, String> {
        let Some(segment) = self.segment.as_ref().filter(|_| [VERSION, SEQ_NO].contains(&name)) else {
            return Ok(None);
        };
        let numbers = self.fields.numbers.of(segment).ok_or_else(|| {
            format!("the field [{name}] can only be read by scripts that have its name written in them")
        })?;
        numbers.of(segment).map(Some).map_err(|error| self.unreadable(error))
    }

    fn document(&self, doc: DocId) -> Result<Option<TantivyDocument>, String> {
        let Some(segment) = &self.segment else { return Ok(None) };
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

    fn word(&self, named: &Named, column: &StrColumn, ord: u64) -> Result<Rc<str>, String> {
        if let Some(word) = named.words.borrow().get(&ord) {
            return Ok(word.clone());
        }
        let mut word = String::new();
        column.ord_to_str(ord, &mut word).map_err(|e| self.unreadable(read_error(e)))?;
        let word: Rc<str> = word.into();
        let mut words = named.words.borrow_mut();
        if words.len() >= MAX_WORDS {
            words.clear();
        }
        if word.len() <= MAX_WORD_LEN {
            words.insert(ord, word.clone());
        }
        Ok(word)
    }
}

impl Host for Documents {
    fn column(&self, name: &str) -> Result<Option<Column>, String> {
        let mut all = self.named.borrow_mut();
        if let Some(id) = all.iter().position(|named| &*named.name == name) {
            return Ok(Some(Column { id, kind: all[id].kind }));
        }
        let Some((held, kind)) = self.fields.find(name)? else { return Ok(None) };
        let (computed, numbers) = (self.computed(name)?, self.numbers(name)?);
        let (column, words) = (OnceCell::new(), RefCell::default());
        all.push(Rc::new(Named { name: name.into(), held, kind, column, words, computed, numbers }));
        Ok(Some(Column { id: all.len() - 1, kind }))
    }

    fn read(&self, column: usize, doc: DocId, out: &mut Values) -> Result<(), Refusal> {
        let named = self.named.borrow()[column].clone();
        if &*named.name == "_index" {
            out.push_str(&self.fields.index);
            return Ok(());
        }
        if let Some(computed) = &named.computed {
            let values = computed.borrow_mut().attempt(doc);
            let over = || Err(Refusal::Because("the work on the request is over".into()));
            values.unwrap_or_else(over)?.iter().for_each(|value| push(value, out));
            return Ok(());
        }
        if let Some(numbers) = &named.numbers {
            let DocNumbers { version, seq_no } = numbers.get(doc);
            out.push_long(if &*named.name == VERSION { version } else { seq_no } as i64);
            return Ok(());
        }
        match self.opened(&named)? {
            Opened::None | Opened::Spans(_) => {}
            Opened::Long(column) => each(column.values_for_doc(doc), |n| out.push_long(n), Ord::cmp),
            Opened::Unsigned(column) => {
                each(column.values_for_doc(doc), |n| out.push_long(n as i64), Ord::cmp)
            }
            Opened::Boolean(column) => each(column.values_for_doc(doc), |b| out.push_bool(b), Ord::cmp),
            Opened::Date(column) => {
                let nanos = column.values_for_doc(doc).map(DateTime::into_timestamp_nanos);
                let unit = if named.kind == FieldKind::DateNanos { 1 } else { 1_000_000 };
                each(nanos, |nanos| out.push_long(nanos.div_euclid(unit)), Ord::cmp);
            }
            Opened::Double(column) => {
                // As precise as the field is, whatever the column holds.
                let rounded = |n: f64| match named.kind {
                    FieldKind::Float => f64::from(n as f32),
                    FieldKind::HalfFloat => to_half(n as f32),
                    _ => n,
                };
                each(column.values_for_doc(doc), |n| out.push_double(rounded(n)), f64::total_cmp);
            }
            Opened::Ip(column) => each_once(column.values_for_doc(doc), |ip| out.push_str(&ip_text(*ip))),
            Opened::Text(column) => {
                let mut read = Ok(());
                each_once(column.term_ords(doc), |ord| match (&read, self.word(&named, column, *ord)) {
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
        let held = Stored::new(mapper.source_of(&stored), mapper.held_apart(&stored));
        Some(stored_values(field, &held))
    }

    fn source(&self, doc: DocId) -> Result<Option<Cow<'_, str>>, String> {
        if !self.has_source {
            return Ok(None);
        }
        let Some(stored) = self.document(doc)? else { return Ok(None) };
        // Where it is not kept there is an empty one.
        let source = self.fields.mapper.source_of(&stored).unwrap_or("{}");
        Ok(Some(Cow::Owned(source.to_owned())))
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
