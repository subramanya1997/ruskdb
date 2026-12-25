//! Where an aggregation gets its values from: a field, with what stands in
//! for it where there is none, and how the values are written.

use std::sync::Arc;

use ruskdb_common::{DOC_COUNT, FieldType, Kind, MODE_FIELD, Problem, Result, java_text};
use ruskdb_dates::{DateFormat, TimeZone};
use ruskdb_geo::{Rules, read_point};
use ruskdb_split::{ConstantField, Reading, parse_ip};
use serde_json::Value;
use tantivy::columnar::MonotonicallyMappableToU64;

use super::bucket::histogram::Limits;
use super::bucket::range::Range;
use super::column::{Column, Filler};
use super::decimal::Decimal;
use super::options::{Options, no_number, not_yet, refused};
use super::tree::Segment;
use super::value::{Format, Held};
use crate::query::Occasion;
use crate::ranking::Ranking;
use crate::scripts::Computed;
use crate::service::QueryContext;

/// The index an aggregation is about to run on.
pub(crate) struct Binding<'a> {
    pub index: &'a str,
    /// Which of the indexes of the search it is.
    pub number: u64,
    pub ctx: &'a Arc<QueryContext>,
    /// What documents have to match to be there at all.
    pub filter: Option<&'a Value>,
    pub occasion: &'a Occasion,
}

/// The kinds of fields an aggregation takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Accepts {
    /// Numbers, dates and booleans.
    Numbers,
    /// Numbers alone.
    Quantities,
    Dates,
    Words,
    Addresses,
    Anything,
    /// The same, where only counts whether there is a value. That is also
    /// known of ranges.
    Presence,
}

/// What is asked for.
#[derive(Debug, Clone, Default)]
pub(crate) struct Source {
    pub field: Option<String>,
    pub missing: Option<Value>,
    pub format: Option<String>,
    pub zone: Option<String>,
    /// The type of an unmapped field.
    pub kind: Option<String>,
}

/// What that means on one index.
#[derive(Debug, Clone)]
pub(crate) struct Values {
    /// None if the index has no such field.
    pub column: Option<String>,
    /// If it is a runtime field.
    pub computed: Option<Computed>,
    pub kind: Option<Kind>,
    /// As the column holds them, and as they are to be read.
    pub stored: Held,
    pub held: Held,
    pub filler: Option<Filler>,
    pub format: Format,
}

/// What finishing needs to know about the values of an aggregation.
#[derive(Debug, Clone, Default)]
pub(crate) struct Shape {
    /// None if no index has the field.
    pub held: Option<Held>,
    pub format: Format,
    /// Of those that have ranges, in the order of the answer.
    pub ranges: Option<Arc<Vec<Range>>>,
    /// Of histograms, where there are buckets in any case.
    pub limits: Limits,
    /// Of those that return documents.
    pub ranking: Option<Arc<Ranking>>,
    /// Of those with several fields.
    pub parts: Vec<Shape>,
}

impl Shape {
    /// For values of several fields together.
    pub fn of_parts(parts: Vec<Shape>) -> Self {
        // There are none if any field has none.
        let held = parts.iter().all(|part| part.held.is_some()).then_some(Held::Word);
        Self { held, parts, ..Self::default() }
    }
}

/// Why there is no `missing` for ranges.
const NO_STAND_IN: &str = "Can't apply missing values on a field of ranges";

fn default_date_format(kind: Option<Kind>) -> &'static str {
    match kind {
        Some(Kind::DateNanos) => "strict_date_optional_time_nanos||epoch_millis",
        _ => "strict_date_optional_time||epoch_millis",
    }
}

pub(crate) fn date_format(pattern: &str) -> Result<DateFormat> {
    DateFormat::parse_pattern(pattern).map_err(|e| refused(format!("Invalid format: [{pattern}]: {e}")))
}

pub(crate) fn time_zone(zone: &str) -> Result<TimeZone> {
    TimeZone::parse(zone).map_err(|e| refused(e.to_string()))
}

impl Source {
    /// Reads the options every aggregation over a field has.
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        if options.has("script") {
            return Err(not_yet("[script] in an aggregation"));
        }
        let source = Self::parse_optional(options)?;
        if source.field.is_none() {
            return Err(refused("Required one of fields [field, script], but none were specified."));
        }
        Ok(source)
    }

    pub fn parse_optional(options: &Options<'_>) -> Result<Self> {
        let missing = match options.get("missing") {
            Some(value @ (Value::Array(_) | Value::Object(_))) => {
                let kind = super::options::token(value);
                let reason = format!("[{}] missing doesn't support values of type: {kind}", options.kind());
                return Err(Problem::bad("x_content_parse_exception", reason).into());
            }
            missing => missing.cloned(),
        };
        let zone = match options.get("time_zone") {
            None => None,
            Some(Value::Number(hours)) => {
                let hours = hours
                    .as_i64()
                    .filter(|h| h.abs() <= 18)
                    .ok_or_else(|| refused(format!("Invalid time zone offset [{hours}]")))?;
                Some(format!("{}{:02}:00", if hours < 0 { '-' } else { '+' }, hours.abs()))
            }
            Some(_) => options.text("time_zone")?.map(str::to_owned),
        };
        if let Some(zone) = &zone {
            time_zone(zone).map_err(|e| options.failed("time_zone", e))?;
        }
        Ok(Self {
            field: options.text("field")?.map(str::to_owned),
            missing,
            format: options.text("format")?.map(str::to_owned),
            zone,
            kind: value_type(options)?,
        })
    }

    pub fn of_field(field: &str) -> Self {
        Self { field: Some(field.to_owned()), ..Self::default() }
    }

    /// Looks the field up. `agg` is the type of the aggregation asking.
    pub fn bind(&self, binding: &Binding<'_>, accepts: Accepts, agg: &str) -> Result<Values> {
        let zone = self.zone.as_deref().map(time_zone).transpose()?;
        let name = self.field.as_deref().unwrap_or_default();
        let mapper = binding.ctx.builder.mapper();
        match name {
            // The same for every document.
            "_index" | MODE_FIELD
                if matches!(accepts, Accepts::Anything | Accepts::Presence | Accepts::Words) =>
            {
                return Ok(Values::same(if name == MODE_FIELD {
                    mapper.mode().name()
                } else {
                    binding.index
                }));
            }
            "_id" => return Err(refused(crate::ranking::no_id_column(mapper))),
            DOC_COUNT | "_routing" | "_source" => {
                return Err(refused(format!(
                    "Fielddata is not supported on field [{name}] of type [{name}]"
                )));
            }
            "_seq_no" | "_version" => return Err(not_yet(format!("[{name}] in an aggregation"))),
            _ => {}
        }
        if let Some(constant) = mapper.constant(name) {
            return self.bind_constant(constant, accepts, agg, zone);
        }
        if let Some(kind) = mapper.special(name) {
            let as_words = matches!(accepts, Accepts::Anything | Accepts::Presence | Accepts::Words);
            return Err(refused(match kind {
                Kind::DenseVector if agg == "cardinality" => {
                    "Cardinality aggregation does not support vector fields".into()
                }
                Kind::DenseVector if as_words => {
                    "String representation of doc values for vector fields is not supported".into()
                }
                Kind::DenseVector => {
                    format!("Field [{name}] of type [dense_vector] is not supported for aggregation [{agg}]")
                }
                kind => crate::fetch::no_column(kind),
            }));
        }
        let holder = mapper.holder(name);
        let mapped = holder.as_ref().map(|(field, _)| *field);
        let field_type = mapped.map(|field| field.field_type);
        let Some(field_type) = field_type.or_else(|| Some(mapper.field(name)?.1)) else {
            return self.bind_unmapped(accepts, zone);
        };
        if mapped.map_or(field_type == FieldType::Text, |field| !field.fast) {
            return Err(crate::ranking::no_column(mapper, binding.index, name));
        }
        let kind = mapped.map(|field| field.kind);
        let held = match field_type {
            FieldType::Text | FieldType::Keyword => Held::Word,
            FieldType::Long => Held::Long,
            FieldType::UnsignedLong => Held::Unsigned,
            FieldType::Double => Held::Double,
            FieldType::Boolean => Held::Boolean,
            FieldType::Date => match mapped.map(|field| (field.kind, field.reading().nanos_per_count)) {
                Some((Kind::DateNanos, _)) => Held::DateNanos,
                Some((_, 1)) => Held::OldDate,
                _ => Held::Date,
            },
            FieldType::Ip => Held::Address,
            FieldType::Binary
                if matches!(accepts, Accepts::Anything | Accepts::Presence | Accepts::Words) =>
            {
                return Err(not_yet(format!("[{agg}] of the field [{name}] of type [binary]")));
            }
            FieldType::Range if accepts == Accepts::Presence => {
                if self.missing.is_some() {
                    return Err(refused(NO_STAND_IN));
                }
                if kind == Some(Kind::IpRange) { Held::Address } else { Held::Long }
            }
            FieldType::Point
                if accepts == Accepts::Presence || matches!(agg, "value_count" | "cardinality") =>
            {
                Held::Long
            }
            FieldType::Range if matches!(agg, "value_count" | "cardinality") => {
                let kind = kind.map_or("range", Kind::name);
                return Err(not_yet(format!("[{agg}] of the field [{name}] of type [{kind}]")));
            }
            FieldType::Range | FieldType::Point => {
                let kind = kind.map_or("range", Kind::name);
                return Err(refused(format!(
                    "Field [{name}] of type [{kind}] is not supported for aggregation [{agg}]"
                )));
            }
            FieldType::Binary => {
                return Err(refused(format!(
                    "Field [{name}] of type [binary] is not supported for aggregation [{agg}]"
                )));
            }
        };
        let taken = match accepts {
            Accepts::Quantities => held.is_number(),
            Accepts::Numbers => held.is_number() || held.is_date() || held == Held::Boolean,
            Accepts::Dates => held.is_number() || held.is_date() || held == Held::Boolean,
            Accepts::Words => held == Held::Word,
            Accepts::Addresses => held == Held::Address,
            Accepts::Anything | Accepts::Presence => true,
        };
        let type_name = kind.map_or("keyword", Kind::name);
        let computed = Computed::of(name, binding.ctx.builder.fields(), binding.occasion);
        let (column, name) = match &holder {
            Some((field, column)) => (column.to_string(), field.name.as_str()),
            None => (name.to_owned(), name),
        };
        if !taken {
            return Err(refused(format!(
                "Field [{name}] of type [{type_name}] is not supported for aggregation [{agg}]"
            )));
        }
        if let Some(shown) = self.kind.as_deref().and_then(shown_value_type) {
            let fits = match shown {
                "string" => held == Held::Word,
                "date" => held.is_date(),
                "ip" => held == Held::Address,
                "boolean" => held == Held::Boolean,
                _ => held.is_number(),
            };
            if !fits {
                return Err(refused(format!(
                    "Field type [{type_name}] is incompatible with specified value_type [{shown}]"
                )));
            }
        }
        let no_custom = |what: &str| {
            refused(format!("Field [{name}] of type [{type_name}] does not support custom {what}"))
        };
        if zone.is_some() && !held.is_date() && accepts != Accepts::Dates {
            return Err(no_custom("time zones"));
        }
        let format = match (held, &self.format) {
            (held, pattern) if held.is_date() => {
                let own = match &computed {
                    Some(computed) => Some(computed.field().reading().format.pattern()),
                    None => binding.ctx.config.mapping.get(name).and_then(|field| field.text("format")),
                };
                let pattern = pattern.as_deref().or(own).unwrap_or(default_date_format(kind));
                Format::date(date_format(pattern)?, zone)
            }
            (Held::Boolean | Held::Word | Held::Address, Some(_)) => return Err(no_custom("formats")),
            (_, Some(_)) if field_type == FieldType::Point => return Err(no_custom("formats")),
            (Held::Boolean, None) => Format::Boolean,
            (Held::Unsigned, None) => Format::Unsigned,
            (Held::Long | Held::Unsigned | Held::Double, Some(pattern)) => decimal(pattern)?,
            _ => Format::Plain,
        };
        let (filler, read) = match &self.missing {
            Some(missing) if field_type == FieldType::Point => {
                let point = read_point(missing, Rules::default()).map_err(refused)?;
                (Some(Filler::Raw(point.held().to_u64())), held)
            }
            _ => self.filler(held, &format)?,
        };
        Ok(Values { column: Some(column), computed, kind, stored: held, held: read, filler, format })
    }

    fn bind_constant(
        &self,
        constant: &ConstantField,
        accepts: Accepts,
        agg: &str,
        zone: Option<TimeZone>,
    ) -> Result<Values> {
        let field = format!("[{}] of type [{}]", constant.name, Kind::ConstantKeyword.name());
        if !matches!(accepts, Accepts::Anything | Accepts::Presence | Accepts::Words) {
            return Err(refused(format!("Field {field} is not supported for aggregation [{agg}]")));
        }
        for (given, what) in [(self.format.is_some(), "formats"), (zone.is_some(), "time zones")] {
            if given {
                return Err(refused(format!("Field {field} does not support custom {what}")));
            }
        }
        if let Some(shown) = self.kind.as_deref().and_then(shown_value_type).filter(|kind| *kind != "string")
        {
            return Err(refused(format!(
                "Field type [{}] is incompatible with specified value_type [{shown}]",
                Kind::ConstantKeyword.name()
            )));
        }
        match constant.value() {
            Some(value) => Ok(Values::same(value)),
            None => self.bind_unmapped(accepts, zone),
        }
    }

    /// The same for histograms of a field whose values are ranges, with how
    /// their ends are read. `None` if the field is of another kind.
    pub fn bind_spans(&self, binding: &Binding<'_>, accepts: Accepts) -> Result<Option<(Values, Reading)>> {
        let name = self.field.as_deref().unwrap_or_default();
        let mapper = binding.ctx.builder.mapper();
        let Some(field) = mapper.mapped(name) else { return Ok(None) };
        let Some(ends) = field.reading().ends.as_deref() else { return Ok(None) };
        if !field.fast {
            return Err(crate::ranking::no_column(mapper, binding.index, name));
        }
        let (name, kind) = (field.name.as_str(), field.kind.name());
        let is_date = ends.kind == Kind::Date;
        if accepts == Accepts::Dates && !is_date {
            return Err(refused(format!("Expected date range type but found range type [{kind}]")));
        }
        let held = match ends.kind {
            Kind::Date => Held::Date,
            Kind::Integer | Kind::Long => Held::Long,
            Kind::Float | Kind::Double => Held::Double,
            _ => {
                let reason = format!("Expected numeric range type but found non-numeric range [{kind}]");
                return Err(refused(reason));
            }
        };
        if self.missing.is_some() {
            return Err(refused(NO_STAND_IN));
        }
        for (given, what) in [(self.format.is_some(), "formats"), (self.zone.is_some(), "time zones")] {
            if given && !is_date {
                let reason = format!("Field [{name}] of type [{kind}] does not support custom {what}");
                return Err(refused(reason));
            }
        }
        let format = if is_date {
            let zone = self.zone.as_deref().map(time_zone).transpose()?;
            let own = binding.ctx.config.mapping.get(name).and_then(|field| field.text("format"));
            let pattern = self.format.as_deref().or(own).unwrap_or(default_date_format(None));
            Format::date(date_format(pattern)?, zone)
        } else {
            Format::Plain
        };
        let column = Some(name.to_owned());
        let (computed, kind) = (None, Some(field.kind));
        let values = Values { column, computed, kind, stored: held, held, filler: None, format };
        Ok(Some((values, ends.clone())))
    }

    fn bind_unmapped(&self, accepts: Accepts, zone: Option<TimeZone>) -> Result<Values> {
        let held = match (self.kind.as_deref(), accepts) {
            (Some("date"), _) | (None, Accepts::Dates) => Held::Date,
            (Some("boolean"), _) => Held::Boolean,
            (Some("ip"), _) | (None, Accepts::Addresses) => Held::Address,
            (Some("double" | "float"), _) | (None, Accepts::Numbers | Accepts::Quantities) => Held::Double,
            (Some("string"), _) | (None, _) => Held::Word,
            (Some(_), _) => Held::Long,
        };
        let format = match (held, &self.format) {
            (Held::Date, pattern) => {
                Format::date(date_format(pattern.as_deref().unwrap_or(default_date_format(None)))?, zone)
            }
            (Held::Boolean, _) => Format::Boolean,
            (Held::Long | Held::Double, Some(pattern)) => decimal(pattern)?,
            _ => Format::Plain,
        };
        let (filler, read) = self.filler(held, &format)?;
        Ok(Values { column: None, computed: None, kind: None, stored: held, held: read, filler, format })
    }

    /// What stands in for missing values, and how the column has to be read
    /// for that.
    fn filler(&self, held: Held, format: &Format) -> Result<(Option<Filler>, Held)> {
        let Some(missing) = &self.missing else { return Ok((None, held)) };
        if held == Held::Word {
            return Ok((Some(Filler::Text(java_text(missing))), held));
        }
        if held == Held::Address {
            let text = java_text(missing);
            let address =
                parse_ip(&text).ok_or_else(|| refused(format!("'{text}' is not an IP string literal.")))?;
            return Ok((Some(Filler::Address(address)), held));
        }
        let number = parse_number(missing, format)?;
        match held.raw(number) {
            Some(raw) => Ok((Some(Filler::Raw(raw)), held)),
            None => Ok((Held::Double.raw(number).map(Filler::Raw), Held::Double)),
        }
    }
}

/// What `value_type` calls the kinds of values, and how errors show them.
const VALUE_TYPES: &[(&[&str], &str)] = &[
    (&["string"], "string"),
    (&["long", "integer", "short", "byte", "number", "numeric"], "byte|short|integer|long"),
    (&["double", "float"], "float|double"),
    (&["date"], "date"),
    (&["ip"], "ip"),
    (&["boolean"], "boolean"),
];

fn shown_value_type(name: &str) -> Option<&'static str> {
    VALUE_TYPES.iter().find(|(names, _)| names.contains(&name)).map(|(_, shown)| *shown)
}

pub(crate) fn value_type(options: &Options<'_>) -> Result<Option<String>> {
    let Some(name) = options.text("value_type")? else { return Ok(None) };
    match shown_value_type(name) {
        Some(_) => Ok(Some(name.to_owned())),
        None => Err(options.failed("value_type", refused(format!("Unknown value type [{name}]")))),
    }
}

pub(crate) fn decimal(pattern: &str) -> Result<Format> {
    Ok(Format::Decimal(Arc::new(Decimal::parse(pattern).map_err(refused)?)))
}

/// A number from a request, which may be written in the format of the field.
pub(crate) fn parse_number(value: &Value, format: &Format) -> Result<f64> {
    let parsed = match (value, format) {
        (Value::Number(number), _) => number.as_f64(),
        (Value::Bool(flag), _) => Some(f64::from(u8::from(*flag))),
        (Value::String(text), Format::Date(date)) => {
            let nanos = date
                .format
                .parse(text, date.zone.as_ref())
                .map_err(|e| Problem::bad("parse_exception", e.to_string()))?;
            Some(nanos.div_euclid(1_000_000) as f64)
        }
        (Value::String(text), Format::Boolean) => match text.as_str() {
            "true" => Some(1.0),
            "false" => Some(0.0),
            _ => {
                return Err(refused(format!(
                    "Cannot parse boolean [{text}], expected either [true] or [false]"
                )));
            }
        },
        (Value::String(text), Format::Decimal(decimal)) => {
            decimal.read(text).or_else(|| text.trim().parse().ok())
        }
        (Value::String(text), _) => text.trim().parse().ok(),
        _ => None,
    };
    parsed.ok_or_else(|| no_number(value))
}

impl Values {
    /// The same text for every document.
    fn same(text: &str) -> Self {
        let filler = Some(Filler::Text(text.to_owned()));
        let (stored, held, format) = (Held::Word, Held::Word, Format::Plain);
        Self { column: None, computed: None, kind: None, stored, held, filler, format }
    }

    pub fn open(&self, segment: &Segment<'_>) -> Result<Column> {
        let column = match (&self.computed, &self.column) {
            (Some(field), _) => segment.sight.column(field, self.stored, segment.reader, segment.budget)?,
            (None, Some(name)) => Column::stored(segment.reader, name, self.stored)?,
            (None, None) => Column::empty(segment.reader.max_doc(), self.stored),
        };
        column.read_as(self.held, self.filler.as_ref())
    }

    /// Whether there may be anything to see.
    pub fn is_unmapped(&self) -> bool {
        self.column.is_none() && self.filler.is_none()
    }

    /// Whether its values are numbers of words or addresses.
    pub fn codes_words(&self) -> bool {
        matches!(self.stored, Held::Word | Held::Address)
    }

    pub fn shape(&self) -> Shape {
        match self.is_unmapped() {
            true => Shape { format: self.format.clone(), ..Shape::default() },
            false => Shape { held: Some(self.held), format: self.format.clone(), ..Shape::default() },
        }
    }
}
