//! Where an aggregation gets its values from: a field, with what stands in
//! for it where there is none, and how the values are written.

use std::cell::Cell;
use std::sync::Arc;

use ruskdb_common::{DOC_COUNT, Error, FieldType, Kind, MODE_FIELD, Problem, Result, java_text};
use ruskdb_dates::{DateFormat, TimeZone};
use ruskdb_script::{Asked, Context};
use ruskdb_split::{ConstantField, Reading, parse_ip};
use serde_json::Value;
use tantivy::columnar::MonotonicallyMappableToU64;

use super::bucket::histogram::Limits;
use super::bucket::range::Range;
use super::column::{Column, Filler};
use super::made::Maker;
use super::meter::Meters;
use super::options::{Options, no_number, not_yet, refused};
use super::tree::Segment;
use super::value::{Format, Held};
use super::valued::Valued;
use crate::decimal::Decimal;
use crate::geo::{asked_point, invalid, off_the_earth};
use crate::query::Occasion;
use crate::ranking::Ranking;
use crate::scripts::{Computed, Ready};
use crate::service::QueryContext;

/// The index an aggregation is about to run on.
pub(crate) struct Binding<'a> {
    pub index: &'a str,
    /// Which of the indexes of the search it is.
    pub number: u64,
    /// Of the documents, and of what is aggregated: these, or the nested
    /// objects at one path in them.
    pub root: &'a Arc<QueryContext>,
    pub ctx: &'a Arc<QueryContext>,
    /// What documents have to match to be there at all.
    pub filter: Option<&'a Value>,
    pub occasion: &'a Occasion,
    /// If the time is to be measured.
    pub meters: Option<&'a Arc<Meters>>,
    pub needs: &'a Cell<Needs>,
    /// The indexes of the search, if they are of use to each other.
    pub others: &'a [Arc<QueryContext>],
}

/// What has to be known before the values that scripts make can be.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Needs {
    /// For which documents.
    pub docs: bool,
    pub scores: bool,
}

impl Binding<'_> {
    /// The nested objects, or the documents, that have a field which these
    /// here do not have.
    fn elsewhere(&self, name: &str) -> Option<&Arc<QueryContext>> {
        let level = self.root.builder.holding(name).level();
        let ctx = level.map_or(self.root, |level| &self.root.levels[level]);
        let has = level != self.ctx.builder.level() && ctx.builder.mapper().holder(name).is_some();
        has.then_some(ctx)
    }

    /// A script that makes values.
    fn script(&self, asked: &Asked) -> Result<Ready> {
        let ready = Ready::new(asked.clone(), Context::Aggs, self.ctx.builder.fields(), self.occasion)?;
        let scores = self.needs.get().scores || ready.script().uses().score;
        self.needs.set(Needs { docs: true, scores });
        Ok(ready)
    }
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
    /// Points on the earth.
    Points,
    Anything,
    /// The same, where only counts whether there is a value. That is also
    /// known of ranges.
    Presence,
}

impl Accepts {
    /// Whether `agg` takes such values.
    fn takes(self, held: Held, agg: &str) -> bool {
        match self {
            Accepts::Quantities => held.is_number(),
            Accepts::Dates if agg == "date_histogram" => held.is_number() || held.is_date(),
            Accepts::Numbers | Accepts::Dates => held.is_number() || held.is_date() || held == Held::Boolean,
            Accepts::Words => held == Held::Word,
            Accepts::Addresses => held == Held::Address,
            // No script makes any.
            Accepts::Points => false,
            Accepts::Anything | Accepts::Presence => true,
        }
    }
}

/// What is asked for.
#[derive(Debug, Clone, Default)]
pub(crate) struct Source {
    pub field: Option<String>,
    /// Makes the values, out of those of the field if there is one.
    pub script: Option<Asked>,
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
    /// If they are not in the index.
    pub maker: Option<Maker>,
    pub kind: Option<Kind>,
    /// As the column holds them, and as they are to be read.
    pub stored: Held,
    pub held: Held,
    pub filler: Option<Filler>,
    pub format: Format,
    pub belongs: Belongs,
}

/// Whose field it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Belongs {
    #[default]
    Here,
    /// That of the nested objects of another level, by its number, or of the
    /// documents: what is aggregated has no value in it.
    Elsewhere(Option<usize>),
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

/// Reads `missing`.
fn stand_in(options: &Options<'_>) -> Result<Option<Value>> {
    match options.get("missing") {
        Some(value @ (Value::Array(_) | Value::Object(_))) => {
            let kind = super::options::token(value);
            let reason = format!("[{}] missing doesn't support values of type: {kind}", options.kind());
            Err(Problem::bad("x_content_parse_exception", reason).into())
        }
        missing => Ok(missing.cloned()),
    }
}

/// The raw value of the point that stands in for missing ones.
fn point_of(missing: &Value) -> Result<Filler> {
    let point = asked_point(missing)?;
    match off_the_earth(point) {
        Some(wrong) => Err(refused(invalid(wrong))),
        None => Ok(Filler::Raw(point.held().to_u64())),
    }
}

impl Source {
    /// Reads the options every aggregation over a field or a script has.
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        Self::parse_field(options)?.with_script(options)?.given()
    }

    /// The same for one of several sources, which may not be both.
    pub fn parse_either(options: &Options<'_>) -> Result<Self> {
        let source = Self::parse_field(options)?.with_script(options)?;
        let how = match (&source.field, &source.script) {
            (None, None) => "null",
            (Some(_), Some(_)) => "configured",
            _ => return Ok(source),
        };
        Err(refused(format!("[field] and [script] cannot both be {how}.  Please specify one or the other.")))
    }

    pub fn with_script(self, options: &Options<'_>) -> Result<Self> {
        Ok(Self { script: options.script("script")?, ..self })
    }

    /// Fails if it says neither.
    pub fn given(self) -> Result<Self> {
        match self.field.is_some() || self.script.is_some() {
            true => Ok(self),
            false => Err(refused("Required one of fields [field, script], but none were specified.")),
        }
    }

    /// The same without a script. There may be no field either.
    pub fn parse_field(options: &Options<'_>) -> Result<Self> {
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
            script: None,
            missing: stand_in(options)?,
            format: options.text("format")?.map(str::to_owned),
            zone,
            kind: value_type(options)?,
        })
    }

    /// The options of aggregations that only take points. Errors say `shown`
    /// is where they have them from.
    pub fn of_points(options: &Options<'_>, shown: &str) -> Result<Self> {
        let field = options.text("field")?.map(str::to_owned);
        let source =
            Self { field, missing: stand_in(options)?, kind: value_type(options)?, ..Self::default() };
        if source.field.is_none() {
            let reason = format!("Required one of fields [{shown}], but none were specified.");
            return Err(refused(reason));
        }
        Ok(source)
    }

    /// The options of those that take a field and what stands in for it, and
    /// nothing else.
    pub fn of_numbers(options: &Options<'_>) -> Result<Self> {
        let field = options.text("field")?.map(str::to_owned);
        if field.is_none() {
            return Err(refused("Required one of fields [field], but none were specified."));
        }
        Ok(Self { field, missing: stand_in(options)?, ..Self::default() })
    }

    pub fn of_field(field: &str) -> Self {
        Self { field: Some(field.to_owned()), ..Self::default() }
    }

    /// Looks up the field and the script. `agg` is the type of the
    /// aggregation asking.
    pub fn bind(&self, binding: &Binding<'_>, accepts: Accepts, agg: &str) -> Result<Values> {
        let Some(asked) = &self.script else { return self.bind_field(binding, accepts, agg) };
        let ready = binding.script(asked)?;
        let maker =
            |field, held| Ok::<_, Error>(Some(Maker::Script(Valued::new(ready, field, held)?.into())));
        let zone = self.zone.as_deref().map(time_zone).transpose()?;
        let asked_for = self.kind.as_deref().map(held_as);
        let refuse = |what: Option<Held>| {
            let what = match what {
                None => "unknown type",
                Some(Held::Word) => "string",
                Some(Held::Double) => "double",
                Some(Held::Date) => "date",
                Some(Held::Boolean) => "boolean",
                Some(Held::Address) => "ip",
                Some(_) => "long",
            };
            Err(refused(format!("Script yielding [{what}] is not supported for aggregation [{agg}]")))
        };
        if self.field.is_none() {
            let meant = self.held_unmapped(accepts);
            if !accepts.takes(meant, agg) {
                return refuse(Some(meant));
            }
            // The type says how results are written. They are not made to be
            // of that type if that is not needed to tell them apart.
            let held = match meant {
                Held::Address => return Err(not_yet("a script with [value_type] ip in an aggregation")),
                _ if matches!(accepts, Accepts::Numbers | Accepts::Quantities) => Held::Double,
                Held::Boolean => Held::Long,
                meant => meant,
            };
            let values = self.without_column(held, self.format_unmapped(meant, zone)?)?;
            return Ok(Values { maker: maker(None, held)?, ..values });
        }
        // What stands in for a value is not given to the script.
        let given = Self { script: None, missing: None, kind: None, ..self.clone() };
        let given = given.bind_field(binding, Accepts::Anything, agg)?;
        if given.is_unmapped() {
            return self.bind_unmapped(binding, accepts, agg, zone);
        }
        let name = self.field.as_deref().unwrap_or_default();
        if given.held == Held::Address || given.kind == Some(Kind::GeoPoint) {
            let kind = given.kind.map_or("ip", Kind::name);
            return Err(not_yet(format!(
                "[script] over the field [{name}] of type [{kind}] in an aggregation"
            )));
        }
        let wants_words = matches!(asked_for, Some(Held::Word | Held::Address));
        if given.held == Held::Word && self.kind.is_some() && !wants_words {
            let kind = given.kind.map_or("keyword", Kind::name);
            return Err(refused(format!("Expected numeric type on field [{name}], but got [{kind}]")));
        }
        let held = match given.held {
            _ if wants_words => Held::Word,
            Held::Word => Held::Word,
            _ if accepts == Accepts::Dates => Held::Date,
            _ => Held::Double,
        };
        if !accepts.takes(asked_for.unwrap_or(given.held), agg) {
            return refuse(asked_for);
        }
        let format = match &given.format {
            // The results are no whole numbers any more.
            _ if held == Held::Word => Format::Plain,
            Format::Unsigned => Format::Plain,
            format => format.clone(),
        };
        let (filler, read) = self.filler(held, &format)?;
        let kind = given.kind;
        Ok(Values {
            column: None,
            maker: maker(Some(given), held)?,
            kind,
            stored: held,
            held: read,
            filler,
            format,
            belongs: Belongs::Here,
        })
    }

    fn bind_field(&self, binding: &Binding<'_>, accepts: Accepts, agg: &str) -> Result<Values> {
        let zone = self.zone.as_deref().map(time_zone).transpose()?;
        let name = self.field.as_deref().unwrap_or_default();
        let mapper = binding.ctx.builder.mapper();
        match name {
            // The same for every document.
            "_index" | MODE_FIELD
                if matches!(accepts, Accepts::Anything | Accepts::Presence | Accepts::Words) =>
            {
                let same = if name == MODE_FIELD { mapper.mode().name() } else { binding.index };
                return Ok(Values::same(same));
            }
            "_id" => return Err(refused(crate::ranking::no_id_column(mapper))),
            "_routing" if mapper.routing().has_column() => {}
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
                kind => crate::fetch::no_column(name, kind),
            }));
        }
        let holder = mapper.holder(name);
        let mapped = holder.as_ref().map(|(field, _)| *field);
        let field_type = mapped.map(|field| field.field_type);
        let Some(field_type) = field_type.or_else(|| Some(mapper.field(name)?.1)) else {
            if let Some(ctx) = binding.elsewhere(name) {
                let values = self.bind_field(&Binding { ctx, ..*binding }, accepts, agg)?;
                if values.maker.is_none() {
                    return Ok(Values { belongs: Belongs::Elsewhere(ctx.builder.level()), ..values });
                }
            }
            return self.bind_unmapped(binding, accepts, agg, zone);
        };
        if mapped.map_or(field_type == FieldType::Text, |field| !field.has_column()) {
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
                if matches!(accepts, Accepts::Presence | Accepts::Points)
                    || matches!(agg, "value_count" | "cardinality") =>
            {
                Held::Long
            }
            FieldType::Range if matches!(agg, "value_count" | "cardinality") => {
                let kind = kind.map_or("range", Kind::name);
                return Err(not_yet(format!("[{agg}] of the field [{name}] of type [{kind}]")));
            }
            FieldType::Range | FieldType::Point | FieldType::Place | FieldType::Shape => {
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
        let type_name = kind.map_or("keyword", Kind::name);
        let computed = Computed::of(name, binding.ctx.builder.fields(), binding.occasion);
        let (column, name) = match &holder {
            Some((field, column)) => (column.to_string(), field.name.as_str()),
            None => (name.to_owned(), name),
        };
        let taken = match accepts {
            Accepts::Points => field_type == FieldType::Point,
            accepts => accepts.takes(held, agg),
        };
        if !taken {
            return Err(refused(format!(
                "Field [{name}] of type [{type_name}] is not supported for aggregation [{agg}]"
            )));
        }
        if let Some(shown) = self.kind.as_deref().and_then(shown_value_type) {
            let fits = match shown {
                _ if field_type == FieldType::Point => false,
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
            Some(missing) if field_type == FieldType::Point => (Some(point_of(missing)?), held),
            _ => self.filler(held, &format)?,
        };
        let (column, maker) = (Some(column), computed.map(Maker::Field));
        Ok(Values { column, maker, kind, stored: held, held: read, filler, format, belongs: Belongs::Here })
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
            None => self.without_column(Held::Word, Format::Plain),
        }
    }

    /// The same for histograms of a field whose values are ranges, with how
    /// their ends are read. `None` if the field is of another kind.
    pub fn bind_spans(&self, binding: &Binding<'_>, accepts: Accepts) -> Result<Option<(Values, Reading)>> {
        let name = self.field.as_deref().filter(|_| self.script.is_none()).unwrap_or_default();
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
        let (maker, kind) = (None, Some(field.kind));
        let values =
            Values { column, maker, kind, stored: held, held, filler: None, format, belongs: Belongs::Here };
        Ok(Some((values, ends.clone())))
    }

    /// The same for a field that the index does not have.
    fn bind_unmapped(
        &self,
        binding: &Binding<'_>,
        accepts: Accepts,
        agg: &str,
        zone: Option<TimeZone>,
    ) -> Result<Values> {
        let name = self.field.as_deref().unwrap_or_default();
        if self.missing.is_some() && self.kind.is_none() {
            // What stands in for its values is of the type that the field has
            // where there is one.
            for root in binding.others {
                let ctx = root.builder.holding(name).level().map_or(root, |level| &root.levels[level]);
                if ctx.builder.mapper().mapped(name).is_none() {
                    continue;
                }
                let (index, needs) = (root.config.name.as_str(), &Cell::default());
                let there = Binding { index, root, ctx, others: &[], needs, ..*binding };
                let field = Self { script: None, ..self.clone() };
                // One that cannot be made sense of is reported by that index.
                if let Ok(values) = field.bind_field(&there, accepts, agg) {
                    return Ok(Values { column: None, maker: None, ..values });
                }
            }
        }
        if accepts == Accepts::Points {
            let filler = self.missing.as_ref().map(point_of).transpose()?;
            let (stored, held, format) = (Held::Long, Held::Long, Format::Plain);
            return Ok(Values {
                column: None,
                maker: None,
                kind: None,
                stored,
                held,
                filler,
                format,
                belongs: Belongs::Here,
            });
        }
        let held = self.held_unmapped(accepts);
        self.without_column(held, self.format_unmapped(held, zone)?)
    }

    /// What values are if no field tells.
    fn held_unmapped(&self, accepts: Accepts) -> Held {
        match (self.kind.as_deref(), accepts) {
            (Some(kind), _) => held_as(kind),
            (None, Accepts::Dates) => Held::Date,
            (None, Accepts::Addresses) => Held::Address,
            (None, Accepts::Numbers | Accepts::Quantities) => Held::Double,
            (None, _) => Held::Word,
        }
    }

    fn format_unmapped(&self, held: Held, zone: Option<TimeZone>) -> Result<Format> {
        Ok(match (held, &self.format) {
            (Held::Date, pattern) => {
                Format::date(date_format(pattern.as_deref().unwrap_or(default_date_format(None)))?, zone)
            }
            (Held::Boolean, _) => Format::Boolean,
            (Held::Long | Held::Double, Some(pattern)) => decimal(pattern)?,
            _ => Format::Plain,
        })
    }

    fn without_column(&self, held: Held, format: Format) -> Result<Values> {
        let (filler, read) = self.filler(held, &format)?;
        Ok(Values {
            column: None,
            maker: None,
            kind: None,
            stored: held,
            held: read,
            filler,
            format,
            belongs: Belongs::Here,
        })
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

/// How values of such a type are held.
fn held_as(name: &str) -> Held {
    match name {
        "date" => Held::Date,
        "boolean" => Held::Boolean,
        "ip" => Held::Address,
        "double" | "float" => Held::Double,
        "string" => Held::Word,
        _ => Held::Long,
    }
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
        Self { column: None, maker: None, kind: None, stored, held, filler, format, belongs: Belongs::Here }
    }

    pub fn open(&self, segment: &Segment<'_>) -> Result<Column> {
        let column = match (&self.maker, &self.column) {
            (Some(maker), _) => segment.sight.column(maker, self.stored, segment)?,
            (None, Some(name)) => Column::stored(segment.reader, name, self.stored)?,
            (None, None) => Column::empty(segment.reader.max_doc(), self.stored),
        };
        column.read_as(self.held, self.filler.as_ref())
    }

    /// Whether there may be anything to see.
    pub fn is_unmapped(&self) -> bool {
        self.column.is_none() && self.maker.is_none() && self.filler.is_none()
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
