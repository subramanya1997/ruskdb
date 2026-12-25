//! Values of the documents of a page read from columns.

use std::collections::HashMap;

use ruskdb_common::{Kind, Problem, Result};
use ruskdb_dates::DateFormat;
use ruskdb_split::{ip_text, read_error};
use serde_json::Value;
use tantivy::columnar::{Column, StrColumn};
use tantivy::{DateTime, DocId, SegmentReader};

use crate::decimal::DecimalFormat;
use crate::leaf::err;
use crate::ranking::{Held, no_column};
use crate::request::FieldAsked;
use crate::service::QueryContext;

/// How the values of a field are written.
#[derive(Debug, Clone)]
pub(crate) enum Format {
    /// As JSON has them.
    Plain,
    Date(DateFormat),
    Decimal(DecimalFormat),
}

/// The format dates of a field are written in if nobody asks for another.
pub(crate) fn date_format(ctx: &QueryContext, name: &str, kind: Kind) -> Result<DateFormat> {
    let own = ctx.config.mapping.get(name).and_then(|field| field.text("format"));
    parse_date_format(own.unwrap_or(match kind {
        Kind::DateNanos => "strict_date_optional_time_nanos",
        _ => "strict_date_optional_time",
    }))
}

pub(crate) fn parse_date_format(pattern: &str) -> Result<DateFormat> {
    DateFormat::parse_pattern(pattern)
        .map_err(|why| Problem::bad("illegal_argument_exception", why.to_string()).into())
}

/// A field to read from its column.
#[derive(Debug, Clone)]
pub(crate) struct ColumnAsked {
    pub name: String,
    held: Held,
    format: Format,
}

impl ColumnAsked {
    /// The fields that a name or pattern stands for. Those that are not
    /// mapped are left out.
    pub fn resolve(asked: &FieldAsked, ctx: &QueryContext, index: &str) -> Result<Vec<Self>> {
        let mapper = ctx.builder.mapper();
        let illegal = |reason: String| Problem::bad("illegal_argument_exception", reason);
        let system = |held| vec![Self { name: asked.name.clone(), held, format: Format::Plain }];
        match (asked.name.as_str(), mapper.system_fields()) {
            ("_seq_no" | "_version", Some(_)) => return Ok(system(Held::Long)),
            ("_ignored", Some(_)) => return Ok(system(Held::Text)),
            ("_id", _) => {
                return Err(illegal("Fielddata access on the _id field is disallowed".into()).into());
            }
            (name @ ("_routing" | "_source" | "_field_names"), _) => {
                let reason = format!("Fielddata is not supported on field [{name}] of type [{name}]");
                return Err(illegal(reason).into());
            }
            _ => {}
        }
        let mut columns = Vec::new();
        for field in mapper.matching(&asked.name) {
            let name = &field.name;
            let held = Held::of(field.kind).filter(|_| field.fast);
            let held = held.ok_or_else(|| no_column(mapper, index, name))?;
            let is_date = matches!(held, Held::Millis | Held::Nanos);
            let format = match asked.format.as_deref().filter(|format| *format != "use_field_mapping") {
                None if is_date => Format::Date(date_format(ctx, name, field.kind)?),
                None => Format::Plain,
                Some(pattern) if is_date => Format::Date(parse_date_format(pattern)?),
                Some(pattern) if held.is_number() && held != Held::Boolean => {
                    Format::Decimal(DecimalFormat::new(pattern).map_err(|why| illegal(why.to_string()))?)
                }
                Some(_) => {
                    return Err(illegal(format!(
                        "Field [{name}] of type [{}] does not support custom formats",
                        field.kind.name()
                    ))
                    .into());
                }
            };
            columns.push(Self { name: name.clone(), held, format });
        }
        Ok(columns)
    }
}

pub(crate) enum Values {
    None,
    Long(Column<i64>),
    Unsigned(Column<u64>),
    Boolean(Column<bool>),
    Date(Column<DateTime>),
    Double(Column<f64>),
    Ip(Column<std::net::Ipv6Addr>),
    Text(StrColumn),
}

impl Values {
    pub fn open(segment: &SegmentReader, name: &str, held: Held) -> Result<Self> {
        let columns = segment.fast_fields();
        Ok(match held {
            Held::Int | Held::Long => columns.column_opt(name).map_err(err)?.map(Self::Long),
            Held::Unsigned => columns.column_opt(name).map_err(err)?.map(Self::Unsigned),
            Held::Boolean => columns.column_opt(name).map_err(err)?.map(Self::Boolean),
            Held::Millis | Held::Nanos => columns.column_opt(name).map_err(err)?.map(Self::Date),
            Held::Double | Held::Float => columns.column_opt(name).map_err(err)?.map(Self::Double),
            Held::Ip => columns.column_opt(name).map_err(err)?.map(Self::Ip),
            Held::Text => columns.str(name).map_err(err)?.map(Self::Text),
        }
        .unwrap_or(Self::None))
    }

    /// In ascending order, and texts only once.
    pub fn texts(&self, doc: DocId) -> Result<Vec<String>> {
        let Self::Text(column) = self else { return Ok(Vec::new()) };
        let mut ords: Vec<u64> = column.term_ords(doc).collect();
        ords.sort_unstable();
        ords.dedup();
        let text = |ord| {
            let mut text = String::new();
            column.ord_to_str(ord, &mut text).map_err(read_error)?;
            Ok(text)
        };
        ords.into_iter().map(text).collect()
    }

    pub fn long(&self, doc: DocId) -> Option<i64> {
        match self {
            Self::Long(column) => column.first(doc),
            _ => None,
        }
    }

    fn show(&self, doc: DocId, format: &Format) -> Result<Vec<Value>> {
        let whole = |n: i64| match format {
            Format::Decimal(format) => format.write(n as f64).into(),
            _ => Value::from(n),
        };
        Ok(match self {
            Self::None => Vec::new(),
            Self::Long(column) => sorted(column.values_for_doc(doc)).into_iter().map(whole).collect(),
            Self::Unsigned(column) => sorted(column.values_for_doc(doc))
                .into_iter()
                .map(|n| match format {
                    Format::Decimal(format) => format.write(n as f64).into(),
                    _ => Value::from(n),
                })
                .collect(),
            Self::Boolean(column) => {
                sorted(column.values_for_doc(doc)).into_iter().map(Value::from).collect()
            }
            Self::Date(column) => {
                let nanos = sorted(column.values_for_doc(doc).map(DateTime::into_timestamp_nanos));
                nanos.into_iter().map(|nanos| show_date(nanos, format)).collect()
            }
            Self::Double(column) => {
                let mut numbers: Vec<f64> = column.values_for_doc(doc).collect();
                numbers.sort_by(f64::total_cmp);
                let show = |n: f64| match format {
                    Format::Decimal(format) => format.write(n).into(),
                    _ => Value::from(n),
                };
                numbers.into_iter().map(show).collect()
            }
            Self::Ip(column) => {
                let mut ips = sorted(column.values_for_doc(doc));
                ips.dedup();
                ips.into_iter().map(|ip| ip_text(ip).into()).collect()
            }
            Self::Text(_) => self.texts(doc)?.into_iter().map(Value::from).collect(),
        })
    }
}

fn sorted<T: Ord>(values: impl Iterator<Item = T>) -> Vec<T> {
    let mut values: Vec<T> = values.collect();
    values.sort_unstable();
    values
}

pub(crate) fn show_date(nanos: i64, format: &Format) -> Value {
    match format {
        Format::Date(format) => format.format(nanos.into(), None).map_or(Value::Null, Value::from),
        _ => nanos.div_euclid(1_000_000).into(),
    }
}

/// Columns opened for one page, each once.
#[derive(Default)]
pub(crate) struct Opened(HashMap<(tantivy::index::SegmentId, String), Values>);

impl Opened {
    pub fn get(&mut self, segment: &SegmentReader, name: &str, held: Held) -> Result<&Values> {
        match self.0.entry((segment.segment_id(), name.to_string())) {
            std::collections::hash_map::Entry::Occupied(found) => Ok(found.into_mut()),
            std::collections::hash_map::Entry::Vacant(free) => {
                Ok(free.insert(Values::open(segment, name, held)?))
            }
        }
    }

    pub fn show(&mut self, segment: &SegmentReader, asked: &ColumnAsked, doc: DocId) -> Result<Vec<Value>> {
        self.get(segment, &asked.name, asked.held)?.show(doc, &asked.format)
    }
}

/// What is known about every document besides its source, by segment, where
/// any document has it.
pub(crate) struct SystemColumns {
    pub ignored: Vec<Option<Values>>,
    pub routing: Vec<Option<Values>>,
}

impl SystemColumns {
    pub fn open(segments: &[SegmentReader]) -> Result<Self> {
        let open = |name: &str| -> Result<Vec<Option<Values>>> {
            let columns = segments.iter().map(|segment| Values::open(segment, name, Held::Text));
            columns
                .map(|column| Ok(Some(column?).filter(|column| !matches!(column, Values::None))))
                .collect()
        };
        Ok(Self { ignored: open("_ignored")?, routing: open("_routing")? })
    }
}
