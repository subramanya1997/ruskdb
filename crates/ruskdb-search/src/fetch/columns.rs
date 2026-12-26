//! Values of the documents of a page read from columns.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use ruskdb_common::{DOC_COUNT, FieldType, Kind, MODE_FIELD, Problem, Result, glob};
use ruskdb_dates::DateFormat;
use ruskdb_geo::{Geometry, Place, Point};
use ruskdb_split::{
    DocNumbers, IGNORED_FIELD, MappedField, Names, ROUTING_FIELD, Reading, Scalar, SourceVectors, Span,
    base64_text, ip_text, read_error,
};
use ruskdb_vector::Numbers;
use serde_json::{Value, json};
use tantivy::columnar::{BytesColumn, Column};
use tantivy::index::SegmentId;
use tantivy::query::{EnableScoring, Query};
use tantivy::{DateTime, DocAddress, DocId, Searcher, SegmentReader};

use crate::aggs::java_double;
use crate::decimal::Decimal;
use crate::leaf::err;
use crate::query::Occasion;
use crate::query::ranges::SpanColumns;
use crate::query::two_steps::Among;
use crate::ranking::{Held, no_column};
use crate::request::FieldAsked;
use crate::scripts::{Computed, Reader, Ready, Run};
use crate::service::QueryContext;
use crate::texts::Texts;

/// How the values of a field are written.
#[derive(Debug, Clone)]
pub(crate) enum Format {
    /// As JSON has them.
    Plain,
    Date(DateFormat),
    Decimal(Decimal),
    /// With how the ends are read, and the form of those that are dates.
    Range(Box<Reading>, DateFormat),
    /// These are for points and shapes, which otherwise are written as in
    /// columns.
    GeoJson,
    Wkt,
    /// The same in bytes.
    Wkb,
}

impl Format {
    pub fn date(&self) -> Option<&DateFormat> {
        match self {
            Self::Date(format) => Some(format),
            _ => None,
        }
    }

    /// What `fields` shows of points and shapes, or why there is no such
    /// format.
    pub fn of_shapes(name: Option<&str>, field: &str) -> std::result::Result<Self, String> {
        Ok(match name {
            None | Some("geojson") => Self::GeoJson,
            Some("wkt") => Self::Wkt,
            Some("wkb") => Self::Wkb,
            Some(form) if form.starts_with("mvt") => {
                return Err(format!("the format [mvt] of the field [{field}] is not supported yet"));
            }
            Some(form) => return Err(format!("Unrecognized geometry format [{form}].")),
        })
    }

    pub fn show_point(&self, point: Point) -> Value {
        let Point { lat, lon } = point;
        match self {
            Self::GeoJson => json!({ "type": "Point", "coordinates": [lon, lat] }),
            Self::Wkt => format!("POINT ({} {})", java_double(lon), java_double(lat)).into(),
            // Little-endian, and a point.
            Self::Wkb => {
                let head = [1, 1, 0, 0, 0];
                base64_text(&[&head[..], &lon.to_le_bytes(), &lat.to_le_bytes()].concat()).into()
            }
            _ => point_text(point).into(),
        }
    }

    /// A place on a flat map.
    pub fn show_place(&self, place: Place) -> Value {
        match self {
            Self::GeoJson | Self::Wkt | Self::Wkb => self.show_shape(&Geometry::from(place)),
            _ => format!("{}, {}", java_double(place.x), java_double(place.y)).into(),
        }
    }

    pub fn show_shape(&self, shape: &Geometry) -> Value {
        match self {
            Self::GeoJson => shape.to_json(),
            Self::Wkt => shape.to_text().into(),
            _ => base64_text(&shape.to_wkb()).into(),
        }
    }

    pub fn show_span(&self, span: Span) -> Value {
        match self {
            Self::Range(ends, format) => ends.show_span(span, format),
            _ => Value::Null,
        }
    }
}

/// The format dates of a field are written in if nobody asks for another.
pub(crate) fn date_format(ctx: &QueryContext, name: &str, kind: Kind) -> Result<DateFormat> {
    if let Some(field) = ctx.builder.mapper().mapped(name).filter(|field| field.runtime.is_some()) {
        return Ok(field.reading().format.clone());
    }
    let name = ctx.builder.mapper().own_name(name);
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
    /// The name to open its column by.
    column: String,
    held: Held,
    format: Format,
    /// The runtime field that has the values, instead of a column.
    computed: Option<Computed>,
    /// What it is for every document, if that is known.
    same: Option<String>,
}

fn unformatted(name: &str, kind: Kind) -> Problem {
    let reason = format!("Field [{name}] of type [{}] does not support custom formats", kind.name());
    Problem::bad("illegal_argument_exception", reason)
}

impl ColumnAsked {
    /// A column that is there for the series of an index.
    pub fn of_series(name: &str) -> Self {
        let (name, column) = (name.to_owned(), name.to_owned());
        Self { name, column, held: Held::Text, format: Format::Plain, computed: None, same: None }
    }

    /// What is `value` for every document.
    pub fn of_same(name: &str, value: &str) -> Self {
        Self { same: Some(value.to_owned()), ..Self::of_series(name) }
    }

    /// Whether the values are among the numbers that are kept beside a
    /// split.
    pub fn is_number(&self) -> bool {
        matches!(self.name.as_str(), "_seq_no" | "_version")
    }

    /// How many fields a name or pattern stands for.
    pub fn count(asked: &FieldAsked, ctx: &QueryContext) -> usize {
        match asked.name.starts_with('_') {
            true => 1,
            false => {
                let mapper = ctx.builder.mapper();
                mapper.holders(&asked.name).count() + mapper.constants_called(&asked.name).count()
            }
        }
    }

    /// The fields that a name or pattern stands for. Those that are not
    /// mapped are left out.
    pub fn resolve(
        asked: &FieldAsked,
        ctx: &QueryContext,
        index: &str,
        occasion: &Occasion,
    ) -> Result<Vec<Self>> {
        let mapper = ctx.builder.mapper();
        let illegal = |reason: String| Problem::bad("illegal_argument_exception", reason);
        let system = |held| {
            let (name, column) = (asked.name.clone(), asked.name.clone());
            vec![Self { name, column, held, format: Format::Plain, computed: None, same: None }]
        };
        match (asked.name.as_str(), mapper.system_fields()) {
            (name @ ("_seq_no" | "_version"), Some(_)) => {
                if name == "_seq_no" {
                    mapper.check_seq_no()?;
                }
                return Ok(system(Held::Long));
            }
            ("_ignored", Some(_)) => return Ok(system(Held::Text)),
            ("_routing", Some(_)) if mapper.routing().has_column() => return Ok(system(Held::Text)),
            ("_id", _) => {
                return Err(illegal(crate::ranking::no_id_column(mapper).into()).into());
            }
            (name @ (DOC_COUNT | "_routing" | "_source" | "_field_names"), _) => {
                let reason = format!("Fielddata is not supported on field [{name}] of type [{name}]");
                return Err(illegal(reason).into());
            }
            (name @ ("_index" | MODE_FIELD), _) => {
                let same = if name == MODE_FIELD { mapper.mode().name() } else { index };
                return Ok(vec![Self::of_same(name, same)]);
            }
            _ => {}
        }
        if let Some((name, field)) = mapper.features_called(&asked.name).next() {
            return Err(illegal(super::features::no_column(name, field.options.kind)).into());
        }
        if let Some((name, _)) = mapper.lookups().find(|(name, _)| glob(&asked.name, name)) {
            return Err(illegal(super::features::no_column(name, Kind::Lookup)).into());
        }
        if let Some(field) = mapper.completions().find(|field| glob(&asked.name, &field.name)) {
            return Err(illegal(super::features::no_column(&field.name, Kind::Completion)).into());
        }
        let format = asked.format.as_deref();
        let mut columns = Vec::new();
        for (name, constant) in mapper.constants_called(&asked.name) {
            if format.is_some_and(|format| format != "use_field_mapping") {
                return Err(unformatted(name, Kind::ConstantKeyword).into());
            }
            columns.extend(constant.value().map(|value| Self::of_same(name, value)));
        }
        for (field, name, column) in mapper.holders(&asked.name) {
            let is_shape = matches!(field.field_type, FieldType::Place | FieldType::Shape);
            if is_shape && field.fast && format.is_some() {
                return Err(unformatted(name, field.kind).into());
            }
            let held = Held::of(field).filter(|_| field.has_column());
            let held = held.ok_or_else(|| no_column(mapper, index, name))?;
            let format = Self::format(field, name, held, format, ctx)?;
            let computed = Computed::of(name, ctx.builder.fields(), occasion);
            let (name, column) = (name.to_owned(), column.into_owned());
            columns.push(Self { name, column, held, format, computed, same: None });
        }
        Ok(columns)
    }

    /// A field whose values its script makes, or makes again.
    pub fn made(
        field: &MappedField,
        asked: Option<&FieldAsked>,
        ctx: &QueryContext,
        occasion: &Occasion,
    ) -> Result<Self> {
        let format = asked.and_then(|asked| asked.format.as_deref());
        let (name, column) = (field.name.clone(), field.name.clone());
        let held = Held::of(field).unwrap_or(Held::Text);
        let format = match held {
            Held::Point => Format::of_shapes(format, &name)
                .map_err(|why| not_fetched(&name, asked.map_or(&name, |asked| &asked.name), why))?,
            _ => Self::format(field, &name, held, format, ctx)?,
        };
        let computed = Computed::made(&name, ctx.builder.fields(), occasion);
        Ok(Self { name, column, held, format, computed, same: None })
    }

    fn format(
        field: &MappedField,
        name: &str,
        held: Held,
        format: Option<&str>,
        ctx: &QueryContext,
    ) -> Result<Format> {
        let illegal = |reason: String| Problem::bad("illegal_argument_exception", reason);
        let is_date = held.is_date() || field.kind == Kind::DateRange;
        let format = match format.filter(|format| *format != "use_field_mapping") {
            None if is_date => Format::Date(date_format(ctx, name, field.kind)?),
            None => Format::Plain,
            // Numbers that may be too large for others are returned as they
            // are.
            Some(_) if matches!(held, Held::Bytes | Held::Unsigned) => Format::Plain,
            Some(pattern) if is_date => Format::Date(parse_date_format(pattern)?),
            Some(pattern) if held.is_number() && held != Held::Boolean => {
                Format::Decimal(Decimal::parse(pattern).map_err(illegal)?)
            }
            Some(_) => {
                return Err(illegal(format!(
                    "Field [{name}] of type [{}] does not support custom formats",
                    field.kind.name()
                ))
                .into());
            }
        };
        Ok(match (&field.reading().ends, format) {
            (Some(ends), Format::Date(format)) => Format::Range(ends.clone(), format),
            (Some(ends), _) => Format::Range(ends.clone(), ends.format.clone()),
            (None, format) => format,
        })
    }
}

pub(crate) enum Values {
    None,
    Long(Column<i64>),
    Unsigned(Column<u64>),
    Boolean(Column<bool>),
    /// With how many nanoseconds each number in it counts for.
    Date(Column<DateTime>, i64),
    Double(Column<f64>),
    Ip(Column<std::net::Ipv6Addr>),
    Text(Texts),
    Bytes(BytesColumn),
    Spans(SpanColumns),
    Points(Column<i64>),
}

impl Values {
    pub fn open(segment: &SegmentReader, name: &str, held: Held) -> Result<Self> {
        let columns = segment.fast_fields();
        Ok(match held {
            Held::Int | Held::Long => columns.column_opt(name).map_err(err)?.map(Self::Long),
            Held::Unsigned => columns.column_opt(name).map_err(err)?.map(Self::Unsigned),
            Held::Boolean => columns.column_opt(name).map_err(err)?.map(Self::Boolean),
            Held::Millis | Held::OldMillis | Held::Nanos => {
                let column = columns.column_opt(name).map_err(err)?;
                column.map(|column| Self::Date(column, held.nanos_per_count()))
            }
            Held::Double | Held::Float => columns.column_opt(name).map_err(err)?.map(Self::Double),
            Held::Ip => columns.column_opt(name).map_err(err)?.map(Self::Ip),
            Held::Text => Texts::open(segment, name)?.map(Self::Text),
            Held::Bytes => columns.bytes(name).map_err(err)?.map(Self::Bytes),
            // No column has any.
            Held::Version => None,
            Held::Point => columns.column_opt(name).map_err(err)?.map(Self::Points),
            Held::Span => SpanColumns::open(segment, name).map_err(err)?.map(Self::Spans),
        }
        .unwrap_or(Self::None))
    }

    /// In ascending order, and texts only once.
    pub fn texts(&self, doc: DocId) -> Result<Vec<String>> {
        let Self::Text(column) = self else { return Ok(Vec::new()) };
        let mut codes = sorted(column.codes(doc));
        codes.dedup();
        let mut texts = Vec::with_capacity(codes.len());
        column.read(&codes, |text| texts.push(String::from_utf8_lossy(text).into_owned()))?;
        Ok(texts)
    }

    fn show(&self, doc: DocId, format: &Format) -> Result<Vec<Value>> {
        let whole = |n: i64| match format {
            Format::Decimal(format) => format.write_whole(n.into()).into(),
            _ => Value::from(n),
        };
        Ok(match self {
            Self::None => Vec::new(),
            Self::Long(column) => sorted(column.values_for_doc(doc)).into_iter().map(whole).collect(),
            Self::Unsigned(column) => {
                sorted(column.values_for_doc(doc)).into_iter().map(Value::from).collect()
            }
            Self::Boolean(column) => {
                sorted(column.values_for_doc(doc)).into_iter().map(Value::from).collect()
            }
            Self::Date(column, unit) => {
                let counts = sorted(column.values_for_doc(doc).map(DateTime::into_timestamp_nanos));
                let nanos = |count: i64| i128::from(count) * i128::from(*unit);
                counts.into_iter().map(|count| show_date(nanos(count), format)).collect()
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
            Self::Bytes(column) => {
                let mut ords = sorted(column.term_ords(doc));
                ords.dedup();
                let bytes = |ord| {
                    let mut bytes = Vec::new();
                    column.ord_to_bytes(ord, &mut bytes).map_err(read_error)?;
                    Ok(base64_text(&bytes).into())
                };
                ords.into_iter().map(bytes).collect::<Result<_>>()?
            }
            Self::Spans(columns) => {
                columns.spans(doc).into_iter().map(|span| format.show_span(span)).collect()
            }
            Self::Points(column) => {
                let points = sorted(column.values_for_doc(doc)).into_iter().map(Point::of_held);
                points.map(|point| format.show_point(point)).collect()
            }
        })
    }
}

/// The error for a field among those that `asked` stands for.
pub(super) fn not_fetched(name: &str, asked: &str, why: String) -> Problem {
    let by = if asked == name { String::new() } else { format!(" which matched [{asked}]") };
    let cause = Problem::bad("illegal_argument_exception", why.clone());
    Problem::bad("illegal_argument_exception", format!("error fetching [{name}]{by}: {why}")).because(cause)
}

/// A value of a runtime field.
fn show_scalar(value: Scalar, format: &Format) -> Value {
    match (value, format) {
        (Scalar::Long(n), Format::Decimal(format)) => format.write_whole(n.into()).into(),
        (Scalar::Double(n), Format::Decimal(format)) => format.write(n).into(),
        (Scalar::Long(n), _) => n.into(),
        (Scalar::Double(n), _) if n.is_finite() => n.into(),
        // The way Java writes what JSON has no numbers for.
        (Scalar::Double(n), _) => match n {
            f64::INFINITY => "Infinity".into(),
            f64::NEG_INFINITY => "-Infinity".into(),
            _ => "NaN".into(),
        },
        (Scalar::Boolean(flag), _) => flag.into(),
        (Scalar::Date(nanos), format) => show_date(nanos, format),
        (Scalar::Ip(ip), _) => ip_text(ip).into(),
        (Scalar::Text(text), _) => text.into(),
        (Scalar::Point(point), format) => format.show_point(point),
        _ => Value::Null,
    }
}

/// A point the way Java's clients read it.
pub(crate) fn point_text(point: Point) -> String {
    format!("{}, {}", java_double(point.lat), java_double(point.lon))
}

fn sorted<T: Ord>(values: impl Iterator<Item = T>) -> Vec<T> {
    let mut values: Vec<T> = values.collect();
    values.sort_unstable();
    values
}

pub(crate) fn show_date(nanos: i128, format: &Format) -> Value {
    match format {
        Format::Date(format) => format.format(nanos, None).map_or(Value::Null, Value::from),
        _ => i64::try_from(nanos.div_euclid(1_000_000)).map_or(Value::Null, Value::from),
    }
}

/// What is opened for one page, each once: columns, what runs its scripts,
/// and queries that are asked whether they match a hit.
#[derive(Default)]
pub(crate) struct Opened {
    columns: HashMap<(SegmentId, String), Values>,
    vectors: HashMap<SegmentId, Arc<SourceVectors>>,
    runs: Vec<(SegmentId, Ready, Run)>,
    readers: Vec<(SegmentId, Computed, Reader)>,
    /// By where the query is, which stays there for as long as it is here.
    queries: HashMap<(SegmentId, usize), Asking>,
}

/// A query, and what goes through the documents that match it.
type Asking = (Arc<dyn Query>, Among);

impl Opened {
    pub fn get(&mut self, segment: &SegmentReader, name: &str, held: Held) -> Result<&Values> {
        match self.columns.entry((segment.segment_id(), name.to_string())) {
            Entry::Occupied(found) => Ok(found.into_mut()),
            Entry::Vacant(free) => Ok(free.insert(Values::open(segment, name, held)?)),
        }
    }

    /// Whether a document matches a query.
    pub fn holds(
        &mut self,
        query: &Arc<dyn Query>,
        searcher: &Searcher,
        DocAddress { segment_ord, doc_id: doc }: DocAddress,
    ) -> Result<bool> {
        let segment = searcher.segment_reader(segment_ord);
        let key = (segment.segment_id(), Arc::as_ptr(query).cast::<()>() as usize);
        // What looks for documents only goes forward.
        let open = self.queries.remove(&key).filter(|(_, among)| among.is_before(doc));
        let (query, mut among) = match open {
            Some(open) => open,
            None => {
                let weight = query.weight(EnableScoring::disabled_from_searcher(searcher)).map_err(err)?;
                (query.clone(), Among::new(weight.scorer(segment, 1.0).map_err(err)?))
            }
        };
        let holds = among.has(doc);
        self.queries.insert(key, (query, among));
        Ok(holds)
    }

    /// The vector a document has in a field.
    pub fn vector(
        &mut self,
        searcher: &Searcher,
        segment: &SegmentReader,
        field: &str,
        doc: DocId,
    ) -> Result<Option<Numbers>> {
        let vectors = self.vectors(searcher, segment.segment_id())?;
        vectors.own().field(field).map_or(Ok(None), |field| field.of(doc))
    }

    /// The vectors of a segment and of the nested objects in it.
    pub fn vectors(&mut self, searcher: &Searcher, segment: SegmentId) -> Result<Arc<SourceVectors>> {
        Ok(match self.vectors.entry(segment) {
            Entry::Occupied(found) => found.get().clone(),
            Entry::Vacant(free) => {
                let vectors = SourceVectors::open(searcher.index().directory(), &segment.uuid_string())?;
                free.insert(Arc::new(vectors)).clone()
            }
        })
    }

    pub fn run(&mut self, script: &Ready, segment: &SegmentReader) -> &mut Run {
        let id = segment.segment_id();
        let found = self.runs.iter().position(|(of, ready, _)| *of == id && ready == script);
        let at = found.unwrap_or_else(|| {
            self.runs.push((id, script.clone(), script.on(segment)));
            self.runs.len() - 1
        });
        &mut self.runs[at].2
    }

    fn reader(&mut self, field: &Computed, segment: &SegmentReader) -> &mut Reader {
        let id = segment.segment_id();
        let found = self.readers.iter().position(|(of, known, _)| *of == id && known == field);
        let at = found.unwrap_or_else(|| {
            self.readers.push((id, field.clone(), field.on(segment)));
            self.readers.len() - 1
        });
        &mut self.readers[at].2
    }

    pub fn show(
        &mut self,
        segment: &SegmentReader,
        asked: &ColumnAsked,
        doc: DocId,
        numbers: Option<DocNumbers>,
    ) -> Result<Vec<Value>> {
        if let Some(same) = &asked.same {
            return Ok(vec![same.as_str().into()]);
        }
        match (asked.name.as_str(), numbers) {
            ("_seq_no", Some(numbers)) => return Ok(vec![numbers.seq_no.into()]),
            ("_version", Some(numbers)) => return Ok(vec![numbers.version.into()]),
            _ => {}
        }
        if let Some(field) = &asked.computed {
            // Without them the search has failed, and nobody sees this hit.
            let values = self.reader(field, segment).values(doc).unwrap_or_default();
            return Ok(values.into_iter().map(|value| show_scalar(value, &asked.format)).collect());
        }
        self.get(segment, &asked.column, asked.held)?.show(doc, &asked.format)
    }
}

/// What is known about every document besides its source, by segment.
pub(crate) struct SystemColumns {
    pub ignored: Vec<Names>,
    pub routing: Vec<Names>,
}

impl SystemColumns {
    pub fn open(segments: &[SegmentReader]) -> Result<Self> {
        let open = |field| segments.iter().map(|segment| Names::open(segment, field)).collect::<Result<_>>();
        Ok(Self { ignored: open(IGNORED_FIELD)?, routing: open(ROUTING_FIELD)? })
    }
}
