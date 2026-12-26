//! What hits are ranked by: a `sort` section resolved against the mapping
//! of an index, and the values it gives documents.

use std::cmp::Ordering;
use std::net::Ipv6Addr;
use std::sync::Arc;

use ruskdb_common::{Error, FieldType, IndexMode, Kind, MODE_FIELD, Problem, Result, java_text};
use ruskdb_dates::{DateFormat, to_nanos};
use ruskdb_script::Context;
use ruskdb_split::{ConstantField, DocMapper, MappedField, ip_text, parse_ip};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tantivy::query::{Occur, Query};

use crate::geo::Measure;
use crate::nested::inside::InsideQuery;
use crate::nested::sort::Within;
use crate::query::guarded::bool_of;
use crate::query::{Occasion, QueryBuilder, on_shard};
use crate::request::{Missing, Mode, NestedSort, NumericType, ScriptKind, SortDistance, SortKey, SortScript};
use crate::response::single;
use crate::scripts::{Computed, Numbered, Ready};
use crate::software_version::SoftwareVersion;

/// What a hit is ranked by, for one key. Numbers of documents without a
/// value are the extreme ones that put them where they belong, as in
/// Elasticsearch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum SortValue {
    Missing,
    // Bit by bit, as JSON has no infinity.
    #[serde(with = "bits32")]
    Score(f32),
    Long(i64),
    Unsigned(u64),
    #[serde(with = "bits64")]
    Double(f64),
    Text(String),
    Ip(Ipv6Addr),
    Version(SoftwareVersion),
}

mod bits32 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &f32, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(value.to_bits())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f32, D::Error> {
        u32::deserialize(deserializer).map(f32::from_bits)
    }
}

mod bits64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(value.to_bits())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        u64::deserialize(deserializer).map(f64::from_bits)
    }
}

impl SortValue {
    /// Not a number if it is none.
    pub(crate) fn number(&self) -> f64 {
        match self {
            SortValue::Score(n) => f64::from(*n),
            SortValue::Long(n) => *n as f64,
            SortValue::Unsigned(n) => *n as f64,
            SortValue::Double(n) => *n,
            _ => f64::NAN,
        }
    }

    /// Ascending order. Values that cannot be compared are equal; whether
    /// there are any is checked beforehand.
    fn compare(&self, other: &Self) -> Ordering {
        use SortValue::{Ip, Long, Text, Unsigned, Version};
        let whole = |value: &Self| match value {
            Long(n) => Some(i128::from(*n)),
            Unsigned(n) => Some(i128::from(*n)),
            _ => None,
        };
        match (self, other) {
            (Text(a), Text(b)) => a.cmp(b),
            (Ip(a), Ip(b)) => a.cmp(b),
            (Version(a), Version(b)) => a.cmp(b),
            _ => match (whole(self), whole(other)) {
                (Some(a), Some(b)) => a.cmp(&b),
                (Some(a), None) => whole_and_double(a, other.number()),
                (None, Some(b)) => whole_and_double(b, self.number()).reverse(),
                // Below zero comes minus zero.
                (None, None) => self.number().total_cmp(&other.number()),
            },
        }
    }
}

/// Exactly, so that whole numbers and others have one order among them.
fn whole_and_double(whole: i128, double: f64) -> Ordering {
    if double.is_nan() {
        return Ordering::Equal;
    }
    // More than fits is far beyond any whole number there is here.
    whole
        .cmp(&(double.trunc() as i128))
        .then_with(|| 0.0.partial_cmp(&double.fract()).unwrap_or(Ordering::Equal))
}

/// How the values of a field are held and compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    /// Whole numbers of up to 32 bits.
    Int,
    Long,
    Unsigned,
    Boolean,
    /// Dates in milliseconds.
    Millis,
    /// The same in a column that counts nanoseconds, as the older formats
    /// have it. Only columns are held like this, not what is made of them.
    OldMillis,
    Nanos,
    Double,
    /// Numbers of up to 32 bits, with a fraction.
    Float,
    Text,
    Ip,
    Bytes,
    /// Made by scripts only.
    Version,
    /// Ranges, which have two columns.
    Span,
    Point,
}

impl Held {
    /// Of a column, if a field of this type has one.
    pub(crate) fn of(field: &MappedField) -> Option<Self> {
        Some(match Self::of_kind(field.kind)? {
            Held::Millis if field.reading().nanos_per_count == 1 => Held::OldMillis,
            held => held,
        })
    }

    fn of_kind(kind: Kind) -> Option<Self> {
        Some(match kind {
            Kind::Integer | Kind::Short | Kind::Byte => Held::Int,
            Kind::Float | Kind::HalfFloat => Held::Float,
            Kind::DateNanos => Held::Nanos,
            kind => match kind.field_type()? {
                FieldType::Text | FieldType::Keyword => Held::Text,
                FieldType::Long => Held::Long,
                FieldType::UnsignedLong => Held::Unsigned,
                FieldType::Double => Held::Double,
                FieldType::Boolean => Held::Boolean,
                FieldType::Date => Held::Millis,
                FieldType::Ip => Held::Ip,
                FieldType::Binary => Held::Bytes,
                FieldType::Range => Held::Span,
                FieldType::Point => Held::Point,
                FieldType::Place | FieldType::Shape => return None,
            },
        })
    }

    pub(crate) fn is_date(self) -> bool {
        matches!(self, Held::Millis | Held::OldMillis | Held::Nanos)
    }

    /// How what is read from such a column is held.
    pub(crate) fn as_read(self) -> Self {
        if self == Held::OldMillis { Held::Millis } else { self }
    }

    /// How many nanoseconds a date in the column counts for each one.
    pub(crate) fn nanos_per_count(self) -> i64 {
        if self == Held::Millis { 1_000_000 } else { 1 }
    }

    pub(crate) fn is_number(self) -> bool {
        !matches!(self, Held::Text | Held::Ip | Held::Bytes | Held::Span | Held::Point | Held::Version)
    }

    /// The name for it in errors about fields that do not go together.
    fn sort_type(self) -> &'static str {
        match self {
            Held::Int => "INT",
            Held::Double => "DOUBLE",
            Held::Float => "FLOAT",
            Held::Text | Held::Ip | Held::Bytes | Held::Span | Held::Point | Held::Version => "STRING",
            _ => "LONG",
        }
    }

    /// The greatest or the least value there is.
    pub(crate) fn extreme(self, greatest: bool) -> SortValue {
        match (self, greatest) {
            (Held::Int, true) => SortValue::Long(i32::MAX.into()),
            (Held::Int, false) => SortValue::Long(i32::MIN.into()),
            (Held::Unsigned, true) => SortValue::Unsigned(u64::MAX),
            (Held::Unsigned, false) => SortValue::Unsigned(0),
            (Held::Double | Held::Float, true) => SortValue::Double(f64::INFINITY),
            (Held::Double | Held::Float, false) => SortValue::Double(f64::NEG_INFINITY),
            (Held::Text | Held::Ip | Held::Bytes | Held::Span | Held::Point | Held::Version, _) => {
                SortValue::Missing
            }
            // Dates counted in nanoseconds begin in 1970.
            (Held::Nanos, false) => SortValue::Long(0),
            (_, true) => SortValue::Long(i64::MAX),
            (_, false) => SortValue::Long(i64::MIN),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum By {
    Score,
    /// The place of a document in its index, after so many others.
    Place(u64),
    /// The values of a column, held as given.
    Column(Held),
    /// The texts under a key of a flattened field, with the
    /// [name](ruskdb_split::column_and_key) to open them by.
    Key(String),
    /// The name of the index, or what else is the same for all of it.
    Index(String),
    /// What a script says.
    Script(Ready),
    /// A runtime field and how its values are held.
    Computed(Computed, Held),
    /// How far away the points of a column are.
    Distance(Measure),
    /// The versions or sequence numbers of documents.
    Numbered(Numbered),
    /// A field this index does not have.
    Nothing,
}

/// Where a document without a value goes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Absent {
    First,
    Last,
    As(SortValue),
}

#[derive(Debug, Clone)]
pub(crate) struct Key {
    pub field: String,
    pub by: By,
    pub descending: bool,
    pub absent: Absent,
    /// `None`: the value that comes first in the order asked for.
    pub mode: Option<Mode>,
    /// What the values are compared as.
    pub held: Held,
    /// How they count time, if they are dates, also where they are compared as
    /// numbers.
    dated: Option<Held>,
    /// How dates are written.
    pub format: Option<DateFormat>,
    /// The nested objects that have the values.
    pub within: Option<Within>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Ranking {
    /// None ranks by score, best first.
    pub keys: Vec<Key>,
    /// Only what comes after these values is wanted.
    pub after: Option<Vec<SortValue>>,
    /// Report scores even though no key needs them.
    pub track_scores: bool,
}

fn illegal(reason: impl Into<String>) -> Error {
    Problem::bad("illegal_argument_exception", reason).into()
}

fn query_shard(reason: impl Into<String>) -> Error {
    Problem::bad("query_shard_exception", reason).into()
}

fn not_a_number(text: &str) -> Error {
    Problem::bad("number_format_exception", format!("For input string: \"{text}\"")).into()
}

impl Key {
    fn new(field: &str, by: By, held: Held, descending: bool) -> Self {
        let (field, dated) = (field.into(), Some(held).filter(|held| held.is_date()));
        let (absent, mode, format, within) = (Absent::Last, None, None, None);
        Self { field, by, descending, absent, mode, held, dated, format, within }
    }

    /// Says which of two values comes first, which takes no mapping, and
    /// nothing else.
    pub(crate) fn order_of(key: &SortKey) -> Self {
        let absent = if key.missing == Missing::First { Absent::First } else { Absent::Last };
        Self { absent, ..Self::new(&key.field, By::Nothing, Held::Long, key.descending) }
    }

    /// The best score first.
    pub(crate) fn score() -> Self {
        Self::new("_score", By::Score, Held::Float, true)
    }

    /// `builder` is the one for what is sorted, documents or nested objects.
    fn resolve(key: &SortKey, builder: &QueryBuilder, occasion: &Occasion, number: u64) -> Result<Self> {
        let holding = builder.holding(&key.field);
        let constant = builder.mapper().constant(&key.field);
        let is_mapped =
            |builder: &QueryBuilder| constant.is_some() || builder.mapper().holder(&key.field).is_some();
        let Some(nested) = &key.nested else {
            let is_known = is_mapped(holding) || holding.mapper().vector(&key.field).is_some();
            if holding.level() == builder.level() || !is_known {
                return Self::resolve_own(key, builder, occasion, number);
            }
            let has_copies = match (builder.level(), holding.level()) {
                (None, Some(level)) => builder.mapper().levels()[level].in_root,
                _ => is_mapped(builder),
            };
            if has_copies {
                return Self::resolve_own(key, builder, occasion, number);
            }
            if builder.level().is_some() {
                // Objects without the field, as good as any others.
                return Ok(Self { by: By::Nothing, ..Self::resolve_own(key, holding, occasion, number)? });
            }
            return Err(query_shard(format!(
                "it is mandatory to set the [nested] context on the nested sort field: [{}].",
                key.field
            )));
        };
        if key.script.is_none() && !is_mapped(holding) {
            // Then it does not matter where it would be.
            return Self::resolve_own(key, builder, occasion, number);
        }
        if key.script.is_none() && constant.is_some_and(|field| field.value().is_some()) {
            return Err(illegal(format!(
                "sorting by the field [{}] of type [{}] of nested objects is not supported yet",
                key.field,
                Kind::ConstantKeyword.name()
            )));
        }
        let is_elsewhere = |path: &str| builder.is_nested(path) && builder.at_path(path).is_none();
        if key.script.is_none()
            && builder.level().is_some()
            && nested.each().any(|one| is_elsewhere(&one.path))
        {
            // These objects have none at such a path.
            return Ok(Self { by: By::Nothing, ..Self::resolve_own(key, holding, occasion, number)? });
        }
        let last = nested.each().last().map_or("", |last| &last.path);
        let inner = match (nested.each().all(|nested| nested.path.is_empty()), builder.at_path(last)) {
            (true, _) => builder,
            (_, Some(inner)) => inner,
            _ => return Err(no_objects(last)),
        };
        let within = Within::resolve(nested, builder, occasion)?;
        let key = match &key.script {
            Some(_) => {
                let own = Self::resolve_own(key, inner, occasion, number)?;
                Self { absent: Absent::As(SortValue::Double(f64::MAX)), mode: key.mode, ..own }
            }
            // The objects may have copies of what is further in.
            None if is_mapped(inner) => Self::resolve_own(key, inner, occasion, number)?,
            // No object at the path has a field that is somewhere else.
            None => Self { by: By::Nothing, ..Self::resolve_own(key, holding, occasion, number)? },
        };
        if key.mode == Some(Mode::Median) {
            return Err(illegal("Unsupported sort mode: MEDIAN"));
        }
        Ok(match within {
            Some(_) => Self { within, ..key },
            None => Self { by: By::Nothing, ..key },
        })
    }

    fn resolve_own(key: &SortKey, builder: &QueryBuilder, occasion: &Occasion, number: u64) -> Result<Self> {
        let (mapper, index) = (builder.mapper(), &*builder.fields().index);
        let whole = mapper.whole_name(&key.field);
        // The columns of splits are not hidden by runtime fields.
        let field = mapper.mapped(&key.field).map_or(&*whole, |mapped| &mapped.name);
        let plain = |by: By, held: Held| Self::new(field, by, held, key.descending);
        if let Some(SortScript { kind, script }) = &key.script {
            let (context, held) = match kind {
                ScriptKind::Number => (Context::NumberSort, Held::Double),
                ScriptKind::Text => (Context::StringSort, Held::Text),
                ScriptKind::Version => (Context::BytesRefSort, Held::Version),
            };
            let ready = Ready::new(script.clone(), context, builder.fields(), occasion)?;
            return Ok(plain(By::Script(ready), held));
        }
        if let Some(asked) = &key.distance {
            let by = distance(asked, builder, &key.field, occasion)?;
            // A document without a point is infinitely far away.
            let absent = match key.descending {
                true => Absent::As(SortValue::Double(f64::INFINITY)),
                false => Absent::Last,
            };
            return Ok(Self { absent, mode: key.mode, ..plain(by, Held::Double) });
        }
        match key.field.as_str() {
            "_score" => return Ok(plain(By::Score, Held::Float)),
            "_doc" => return Ok(plain(By::Place(0), Held::Long)),
            "_shard_doc" => return Ok(plain(By::Place(number << PLACE_BITS), Held::Long)),
            "_index" => return Ok(plain(By::Index(index.to_string()), Held::Text)),
            MODE_FIELD => return Ok(plain(By::Index(mapper.mode().name().to_string()), Held::Text)),
            "_id" => return Err(illegal(no_id_column(mapper))),
            _ => {}
        }
        let constant = mapper.constant(&key.field);
        let numbered = Numbered::of(&key.field, builder.fields(), occasion).map_err(on_shard)?;
        if numbered.is_some() && builder.level().is_some() {
            return Err(illegal(format!("sorting nested objects by [{field}] is not supported yet")));
        }
        let (by, native, kind) = match (numbered, mapper.holder(&key.field)) {
            (Some(numbered), _) => (By::Numbered(numbered), Held::Long, Kind::Long),
            (None, Some((mapped, column))) => {
                if let Some(reason) = unsorted(mapped).filter(|_| mapped.fast) {
                    return Err(illegal(reason));
                }
                let held = Held::of(mapped).filter(|_| mapped.has_column());
                let held = held.ok_or_else(|| no_column(mapper, index, field))?;
                if held == Held::Span {
                    let reason = format!("Sorting by range field [{field}] is not supported");
                    return Err(illegal(reason));
                }
                if held == Held::Bytes {
                    let kind = mapped.kind.name();
                    return Err(illegal(format!(
                        "sorting by the field [{field}] of type [{kind}] is not supported yet"
                    )));
                }
                let by = match Computed::of(&key.field, builder.fields(), occasion) {
                    Some(computed) => By::Computed(computed, held),
                    None if column != field => By::Key(column.into_owned()),
                    None => By::Column(held),
                };
                (by, held, mapped.kind)
            }
            _ if constant.is_some() => {
                let value = constant.and_then(ConstantField::value);
                let by = value.map_or(By::Nothing, |value| By::Index(value.to_owned()));
                (by, Held::Text, Kind::ConstantKeyword)
            }
            _ => match (key.field.as_str(), mapper.system_fields(), &key.unmapped_type) {
                ("_ignored", Some(_), _) => (By::Column(Held::Text), Held::Text, Kind::Keyword),
                ("_routing", Some(_), _) if mapper.routing().has_column() => {
                    (By::Column(Held::Text), Held::Text, Kind::Keyword)
                }
                (name, _, _) if mapper.lookup(name).is_some() => {
                    return Err(illegal(crate::fetch::no_column(name, Kind::Lookup)));
                }
                (_, _, Some(kind)) => {
                    let named = Kind::parse(kind)
                        .ok_or_else(|| illegal(format!("No mapper found for type [{kind}]")))?;
                    // What cannot be sorted by has no order to put it in.
                    let held = Held::of_kind(named).filter(|_| named.has_column()).ok_or_else(|| {
                        illegal(format!("[unmapped_type] does not support fields of type [{kind}]"))
                    })?;
                    (By::Nothing, held, named)
                }
                _ if mapper.vector(&key.field).is_some() => {
                    let name = &key.field;
                    return Err(illegal(format!(
                        "Field [{name}] of type [dense_vector] doesn't support sort"
                    )));
                }
                _ if mapper.special(&key.field).is_some() => {
                    let kind = mapper.special(&key.field).unwrap_or(Kind::SparseVector);
                    return Err(illegal(crate::fetch::no_column(&key.field, kind)));
                }
                _ => {
                    return Err(query_shard(format!(
                        "No mapping found for [{}] in order to sort on",
                        key.field
                    )));
                }
            },
        };
        let is_date = native.is_date();
        if !native.is_number() {
            if matches!(key.mode, Some(Mode::Sum | Mode::Avg | Mode::Median)) {
                return Err(query_shard("we only support AVG, MEDIAN and SUM on number based fields"));
            }
            if key.numeric_type.is_some() {
                return Err(query_shard(format!(
                    "[numeric_type] option cannot be set on a non-numeric field, got {}",
                    kind.name()
                )));
            }
        }
        // Fractions of dates are numbers like any others.
        let as_long = is_date && key.numeric_type == Some(NumericType::Long);
        let held = match key.numeric_type {
            None => native.as_read(),
            // They would not fit.
            Some(NumericType::Long | NumericType::Date) if native == Held::Unsigned => native,
            Some(NumericType::Long) => Held::Long,
            Some(NumericType::Double) => Held::Double,
            Some(NumericType::Date) => Held::Millis,
            Some(NumericType::DateNanos) => Held::Nanos,
        };
        // Numbers count as milliseconds.
        if key.numeric_type == Some(NumericType::DateNanos) && !is_date {
            return Err(illegal(format!(
                "[numeric_type] cannot make nanoseconds of the [{}] field [{}]",
                kind.name(),
                key.field
            )));
        }
        let format = match &key.format {
            Some(pattern) if is_date => {
                Some(DateFormat::parse_pattern(pattern).map_err(|why| illegal(why.to_string()))?)
            }
            Some(_) if native.is_number() => {
                return Err(illegal(format!(
                    "[format] is supported for dates only, and [{}] is of type [{}]",
                    key.field,
                    kind.name()
                )));
            }
            Some(_) => {
                return Err(illegal(format!(
                    "Field [{}] of type [{}] does not support custom formats",
                    key.field,
                    kind.name()
                )));
            }
            None => None,
        };
        let absent = match &key.missing {
            Missing::Last => Absent::Last,
            Missing::First => Absent::First,
            Missing::Value(value) => Absent::As(stand_in(value, held)?),
        };
        let sorted = Self { absent, mode: key.mode, format, ..plain(by, held) };
        Ok(if as_long { Self { dated: Some(native.as_read()), ..sorted } } else { sorted })
    }

    /// What documents are grouped by, one of each group being shown.
    pub(crate) fn of_groups(field: &str, mapper: &DocMapper) -> Result<Self> {
        let refused = |field: &str, kind: Kind| {
            let kind = kind.name();
            illegal(format!("collapse is not supported for the field [{field}] of the type [{kind}]"))
        };
        if let Some(constant) = mapper.constant(field) {
            return Err(refused(&constant.name, Kind::ConstantKeyword));
        }
        if let Some(kind) = mapper.special(field) {
            return Err(refused(field, kind));
        }
        let Some((mapped, _)) = mapper.holder(field) else {
            let inside = mapper.level_around(mapper.own_name(field));
            let unknown = || illegal(format!("no mapping found for `{field}` in order to collapse on"));
            let groups = Self::of_groups(field, &inside.ok_or_else(unknown)?.mapper)?;
            // Its values are those of nested objects, so documents have none.
            return Ok(Self { by: By::Nothing, held: Held::Text, ..groups });
        };
        let field = mapped.name.as_str();
        let held = Held::of(mapped).filter(|held| {
            (held.is_number() || *held == Held::Text)
                && !held.is_date()
                && *held != Held::Boolean
                && mapped.field_type != FieldType::Text
                && mapped.runtime.is_none()
                && mapped.kind != Kind::Flattened
        });
        match held {
            None => Err(refused(field, mapped.kind)),
            Some(_) if !mapped.fast => {
                Err(illegal(format!("cannot collapse on field `{field}` without `doc_values`")))
            }
            Some(held) => Ok(Self::new(field, By::Column(held), held, true)),
        }
    }

    /// The value of documents that have none.
    pub(crate) fn absent_value(&self) -> SortValue {
        match &self.absent {
            Absent::As(value) => value.clone(),
            absent => self.held.extreme((*absent == Absent::Last) != self.descending),
        }
    }

    /// Orders so that the best hit comes first.
    pub(crate) fn compare(&self, a: &SortValue, b: &SortValue) -> Ordering {
        let first = self.absent == Absent::First;
        match (a == &SortValue::Missing, b == &SortValue::Missing) {
            (true, true) => Ordering::Equal,
            (true, false) if first => Ordering::Less,
            (true, false) => Ordering::Greater,
            (false, true) if first => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) if self.descending => b.compare(a),
            (false, false) => a.compare(b),
        }
    }

    /// A value given in `search_after`.
    fn after(&self, value: &Value, at: usize, mapper: &DocMapper) -> Result<SortValue> {
        if value.is_null() {
            return match (self.held.is_number(), self.format.is_some()) {
                (false, _) => Ok(SortValue::Missing),
                // Where dates are written out, one that is missing is null.
                (true, true) => Ok(self.absent_value()),
                (true, false) => Err(illegal(format!(
                    "[search_after] value at position {at} cannot be null for sort field [{}] of type [{}].",
                    self.field,
                    self.held.sort_type()
                ))),
            };
        }
        let text = java_text(value);
        let failed = || {
            let cause = format!("For input string: \"{text}\"");
            let cause = Problem::bad("number_format_exception", cause);
            let reason = format!("Failed to parse search_after value for field [{}].", self.field);
            Error::from(Problem::bad("illegal_argument_exception", reason).because(cause))
        };
        if let (Some(dated), true) = (self.dated, value.is_string()) {
            return self.after_date(&text, dated, mapper);
        }
        Ok(match self.held {
            _ if self.by == By::Score => SortValue::Score(text.parse().map_err(|_| failed())?),
            Held::Text => SortValue::Text(text),
            Held::Version => SortValue::Version(SoftwareVersion::new(text)),
            Held::Ip => SortValue::Ip(parse_ip(&text).ok_or_else(|| {
                illegal(format!("Failed to parse search_after value for field [{}].", self.field))
            })?),
            Held::Double => SortValue::Double(text.parse().map_err(|_| failed())?),
            // Read with the digits it has, which are those that are shown.
            Held::Float => SortValue::Double(text.parse::<f32>().map_err(|_| failed())?.into()),
            Held::Unsigned => SortValue::Unsigned(text.parse().map_err(|_| failed())?),
            Held::Boolean if text == "true" => SortValue::Long(1),
            Held::Boolean if text == "false" => SortValue::Long(0),
            _ => SortValue::Long(match (text.parse::<i64>(), text.parse::<f64>()) {
                (Ok(n), _) => n,
                (_, Ok(n)) if !n.is_nan() => n as i64,
                _ => return Err(failed()),
            }),
        })
    }

    /// The same for a date that is written out, where dates count time as
    /// `dated` does.
    fn after_date(&self, text: &str, dated: Held, mapper: &DocMapper) -> Result<SortValue> {
        if text.starts_with("now") {
            let why = "could not read the current timestamp";
            return Err(Problem::bad("parse_exception", why).into());
        }
        // In the format it was written in, which is the field's own unless the
        // sort has one.
        let nanos = match (&self.format, mapper.mapped(&self.field).map(MappedField::reading)) {
            (Some(format), _) => format.date_math(text, 0, None, false).ok(),
            (None, Some(reading)) => {
                let read = || reading.format.date_math(text, 0, None, false).ok();
                reading.counted_date(text).or_else(read)
            }
            (None, None) => None,
        };
        if let (Some(nanos), Held::Nanos) = (nanos, dated) {
            to_nanos(nanos).map_err(|why| illegal(why.to_string()))?;
        }
        let count = |nanos: i128| i64::try_from(nanos.div_euclid(dated.nanos_per_count().into())).ok();
        let count = nanos.and_then(count).ok_or_else(|| {
            let reason = format!("failed to parse date field [{text}] of [search_after]");
            Error::from(Problem::bad("parse_exception", reason))
        })?;
        Ok(SortValue::Long(count))
    }

    /// A value the way Elasticsearch shows it.
    pub(crate) fn show(&self, value: &SortValue) -> Value {
        match value {
            SortValue::Missing => Value::Null,
            SortValue::Score(score) => single(*score),
            SortValue::Long(n) => match &self.format {
                // Which no date is, but what stands for one that is missing.
                Some(_) if matches!(*n, i64::MIN | i64::MAX) => Value::Null,
                Some(format) => {
                    let nanos =
                        i128::from(*n) * i128::from(self.dated.unwrap_or(self.held).nanos_per_count());
                    format.format(nanos, None).map_or(Value::Null, Value::from)
                }
                None => (*n).into(),
            },
            SortValue::Unsigned(n) => (*n).into(),
            SortValue::Double(n) if n.is_nan() => "NaN".into(),
            SortValue::Double(n) if n.is_infinite() => {
                if *n > 0.0 {
                    "Infinity".into()
                } else {
                    "-Infinity".into()
                }
            }
            SortValue::Double(n) if self.held == Held::Float => single(*n as f32),
            SortValue::Double(n) => (*n).into(),
            SortValue::Text(text) => text.clone().into(),
            SortValue::Ip(ip) => ip_text(*ip).into(),
            SortValue::Version(version) => version.text.clone().into(),
        }
    }

    /// Whether a script makes words to order by, which no column has.
    pub(crate) fn is_worded(&self) -> bool {
        match self.by {
            By::Script(_) => !self.held.is_number(),
            By::Computed(_, held) => held == Held::Text,
            _ => false,
        }
    }
}

fn distance(asked: &SortDistance, builder: &QueryBuilder, name: &str, occasion: &Occasion) -> Result<By> {
    let illegal = |reason: String| on_shard(Problem::bad("illegal_argument_exception", reason));
    let (mapper, fields) = (builder.mapper(), builder.fields());
    match mapper.mapped(name) {
        None if asked.ignores_unmapped => Ok(By::Nothing),
        None => Err(illegal(format!("failed to find mapper for [{name}] for geo distance based sort"))),
        Some(field) if field.field_type != FieldType::Point => Err(illegal(format!(
            "unable to apply geo distance sort to field [{name}] of type [{}]",
            field.kind.name()
        ))),
        Some(field) if !field.fast => Err(no_column(mapper, &fields.index, name)),
        Some(_) => {
            let (computed, mishap) = (Computed::of(name, fields, occasion), occasion.mishap.clone());
            Ok(By::Distance(Measure { distance: asked.distance.clone(), computed, mishap }))
        }
    }
}

/// The `missing` value of a sort, which for numbers has to be one.
fn stand_in(value: &Value, held: Held) -> Result<SortValue> {
    let text = java_text(value);
    let number = |text: &str| text.trim().parse::<f64>().map_err(|_| not_a_number(text));
    Ok(match held {
        Held::Text => SortValue::Text(text),
        Held::Ip => SortValue::Ip(
            parse_ip(&text).ok_or_else(|| illegal(format!("'{text}' is not an IP string literal.")))?,
        ),
        Held::Double => SortValue::Double(number(&text)?),
        Held::Float => SortValue::Double((number(&text)? as f32).into()),
        Held::Unsigned => match text.trim().parse() {
            Ok(n) => SortValue::Unsigned(n),
            Err(_) => SortValue::Unsigned(number(&text)? as u64),
        },
        _ => match text.trim().parse() {
            Ok(n) => SortValue::Long(n),
            Err(_) => SortValue::Long(number(&text)? as i64),
        },
    })
}

/// Places in an index take up so many bits. The number of the index among
/// those that are searched goes above them, so `_shard_doc` tells all
/// documents of a search apart.
pub(crate) const PLACE_BITS: u32 = 40;

impl Within {
    /// `builder` is the one for what is sorted. `None` if there are no objects
    /// in that at the path, or no path is given.
    fn resolve(nested: &NestedSort, builder: &QueryBuilder, occasion: &Occasion) -> Result<Option<Self>> {
        let (mut from, mut found) = (builder.level(), None);
        let mut filter: Option<Arc<dyn Query>> = None;
        for one in nested.each().filter(|one| !one.path.is_empty()) {
            let inner = builder.at_path(&one.path).ok_or_else(|| no_objects(&one.path))?;
            let Some(level) = inner.level() else { return Err(no_objects(&one.path)) };
            // What is in objects that do not count does not count.
            let outer = filter.take().map(|around| -> Box<dyn Query> {
                let is_same = from == Some(level);
                if is_same { around.box_clone() } else { Box::new(InsideQuery { around, from, level }) }
            });
            let own = one.filter.as_ref().map(|filter| builder.build_among(Some(level), filter, occasion));
            let own = own.transpose()?;
            filter = match (outer, own.map(|own| own.query)) {
                (None, own) => own.map(Arc::from),
                (Some(outer), None) => Some(Arc::from(outer)),
                (Some(outer), Some(own)) => {
                    let both = vec![(Occur::Must, own), (Occur::Must, outer)];
                    Some(bool_of(both, 0).into())
                }
            };
            (from, found) = (Some(level), Some(level).filter(|_| Some(level) != builder.level()));
        }
        let most = nested.max_children.map_or(usize::MAX, |most| usize::try_from(most).unwrap_or(0));
        let mishap = occasion.mishap.clone();
        Ok(found.map(|level| Self { around: builder.level(), level, filter, most, mishap }))
    }
}

fn no_objects(path: &str) -> Error {
    query_shard(format!("[nested] failed to find nested object under path [{path}]"))
}

impl Ranking {
    /// `number` says which of the indexes of the search this one is.
    pub(crate) fn resolve(
        keys: &[SortKey],
        after: Option<&[Value]>,
        track_scores: bool,
        builder: &QueryBuilder,
        occasion: &Occasion,
        number: u64,
    ) -> Result<Self> {
        let keys: Vec<Key> =
            keys.iter().map(|key| Key::resolve(key, builder, occasion, number)).collect::<Result<_>>()?;
        let after = match after {
            None => None,
            Some(_) if keys.is_empty() => return Err(illegal("Sort must contain at least one field.")),
            Some(values) if values.len() != keys.len() => {
                return Err(illegal(format!(
                    "search_after has {} value(s) but sort has {}.",
                    values.len(),
                    keys.len()
                )));
            }
            Some(values) => {
                let read = keys.iter().zip(values).enumerate();
                let after = |(at, (key, value)): (usize, (&Key, &Value))| {
                    key.after(value, at, builder.holding(&key.field).mapper())
                };
                Some(read.map(after).collect::<Result<_>>()?)
            }
        };
        Ok(Self { keys, after, track_scores })
    }

    /// Whether a script it goes by looks at the score.
    pub(crate) fn asks_score(&self) -> bool {
        let asks = |key: &Key| matches!(&key.by, By::Script(ready) if ready.script().uses().score);
        self.keys.iter().any(asks)
    }

    /// Whether hits carry a score.
    pub(crate) fn scores(&self) -> bool {
        self.keys.is_empty() || self.track_scores || self.keys.iter().any(|key| key.by == By::Score)
    }

    /// Orders two hits, each given by its sort values and score, so that the
    /// best comes first.
    pub(crate) fn compare(&self, a: (&[SortValue], f32), b: (&[SortValue], f32)) -> Ordering {
        if self.keys.is_empty() {
            return b.1.total_cmp(&a.1);
        }
        let mut each = self.keys.iter().zip(a.0.iter().zip(b.0)).map(|(key, (a, b))| key.compare(a, b));
        each.find(|ordering| ordering.is_ne()).unwrap_or(Ordering::Equal)
    }

    /// Checks that the hits of two indexes can be ranked together.
    pub(crate) fn goes_with(&self, other: &Self) -> Result<(), Problem> {
        for (a, b) in self.keys.iter().zip(&other.keys) {
            let (one, two) = (a.held.sort_type(), b.held.sort_type());
            let reason = if (a.held == Held::Unsigned) != (b.held == Held::Unsigned) {
                "Can't do sort across indices, as a field has [unsigned_long] type in one index, and different \
                 type in another index!"
                    .to_string()
            } else if a.held.is_number() != b.held.is_number() || (a.held == Held::Ip) != (b.held == Held::Ip)
            {
                format!(
                    "Can't sort on field [{}]; the field has incompatible sort types: [{one}] and [{two}] across \
                     shards!",
                    a.field
                )
            } else {
                continue;
            };
            return Err(Problem::bad("illegal_argument_exception", reason));
        }
        Ok(())
    }
}

/// Whether numbers of a kind have fractions, if it is one of numbers.
pub(crate) fn is_fraction(kind: Kind) -> Option<bool> {
    match Held::of_kind(kind)? {
        Held::Double | Held::Float => Some(true),
        Held::Int | Held::Long => Some(false),
        _ => None,
    }
}

/// Why ids cannot be read document by document.
pub(crate) fn no_id_column(mapper: &DocMapper) -> &'static str {
    match mapper.mode() {
        IndexMode::Standard | IndexMode::LogsDb | IndexMode::VectorDb | IndexMode::Lookup => {
            "Fielddata access on the _id field is disallowed: it has no column"
        }
        IndexMode::TimeSeries => "Fielddata is not supported on [_id] field in [time_series] indices",
    }
}

/// Why nobody sorts by where something is.
fn unsorted(field: &MappedField) -> Option<String> {
    let (kinds, how) = match field.kind {
        Kind::GeoPoint if field.runtime.is_some() => ("geo_point", "geo_distance"),
        Kind::GeoPoint | Kind::Point => ("geo_point or point", "geo_distance"),
        Kind::GeoShape => ("geo_shape", "geo_distance"),
        Kind::Shape => ("shape", "cartesian_distance"),
        _ => return None,
    };
    Some(format!("can't sort on {kinds} field without using specific sorting feature, like {how}"))
}

/// The error for a field whose values cannot be read document by document.
pub(crate) fn no_column(mapper: &DocMapper, index: &str, name: &str) -> Error {
    let holder = mapper.holder(name).map(|(field, _)| field);
    if let Some(why) = holder.and_then(MappedField::without_fielddata) {
        return illegal(why);
    }
    let (kind, name) = holder.map_or(("keyword", name), |field| (field.kind.name(), &field.name));
    illegal(match mapper.field(name) {
        _ if kind == "match_only_text" => format!("{kind} fields do not support sorting and aggregations"),
        _ if kind == "search_as_you_type" => {
            format!("Fielddata is not supported on field [{name}] of type [{kind}]")
        }
        Some((_, FieldType::Place)) if holder.is_some_and(|field| field.fast) => {
            "scripts and term aggs are not supported by point doc values".into()
        }
        Some((_, FieldType::Shape)) if holder.is_some_and(|field| field.fast) => {
            "scripts and term aggs are not supported by geo_shape or shape doc values".into()
        }
        Some((_, FieldType::Text)) => format!(
            "Fielddata is disabled on [{name}] in [{index}]. Text fields cannot be sorted or aggregated on; use a \
             keyword field instead, or set fielddata=true on [{name}], which keeps the words of all its \
             documents in memory."
        ),
        _ => format!(
            "Can't load fielddata on [{name}] because fielddata is unsupported on fields of type [{kind}]. Use doc \
             values instead."
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(held: Held, descending: bool, absent: Absent) -> Key {
        Key { absent, ..Key::new("f", By::Column(held), held, descending) }
    }

    #[test]
    fn missing_values_go_where_they_are_told() {
        for held in [Held::Int, Held::Long, Held::Unsigned, Held::Double, Held::Text, Held::Ip] {
            let present = match held {
                Held::Text => SortValue::Text("x".into()),
                Held::Ip => SortValue::Ip(Ipv6Addr::LOCALHOST),
                Held::Double => SortValue::Double(5.0),
                Held::Unsigned => SortValue::Unsigned(5),
                _ => SortValue::Long(5),
            };
            for descending in [false, true] {
                for (absent, wanted) in [(Absent::Last, Ordering::Less), (Absent::First, Ordering::Greater)] {
                    let key = key(held, descending, absent);
                    let missing = key.absent_value();
                    assert_eq!(key.compare(&present, &missing), wanted, "{key:?}");
                    assert_eq!(key.compare(&missing, &present), wanted.reverse(), "{key:?}");
                }
            }
        }
    }

    #[test]
    fn values_are_shown_as_their_type() {
        let show = |held, value| key(held, false, Absent::Last).show(&value).to_string();
        assert_eq!(show(Held::Float, SortValue::Double(1.1f32.into())), "1.1");
        assert_eq!(show(Held::Double, SortValue::Double(f64::INFINITY)), "\"Infinity\"");
        assert_eq!(show(Held::Int, key(Held::Int, false, Absent::Last).absent_value()), "2147483647");
        assert_eq!(show(Held::Text, SortValue::Missing), "null");
        assert_eq!(show(Held::Double, SortValue::Long(3)), "3");
    }

    #[test]
    fn numbers_of_different_types_compare() {
        let key = key(Held::Long, false, Absent::Last);
        assert_eq!(key.compare(&SortValue::Long(3), &SortValue::Double(3.5)), Ordering::Less);
        assert_eq!(key.compare(&SortValue::Double(3.5), &SortValue::Long(4)), Ordering::Less);
    }
}
