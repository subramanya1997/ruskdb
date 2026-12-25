//! The classes scripts can name, and static types made of them.

use std::collections::HashMap;
use std::sync::LazyLock;

/// A class, as an index into `CLASSES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ClassId(pub u16);

/// Declares a constant for every class, with its full name and the classes
/// and interfaces directly above it. Those must come first in the list.
macro_rules! classes {
    ($($id:ident $name:literal : $($parent:ident)*;)*) => {
        /// Only counts them.
        #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
        enum Place { $($id),* }
        $(pub(crate) const $id: ClassId = ClassId(Place::$id as u16);)*
        static CLASSES: &[(&str, &[ClassId])] = &[$(($name, &[$($parent),*])),*];
    };
}

classes! {
    OBJECT "java.lang.Object":;
    COMPARABLE "java.lang.Comparable":;
    CHAR_SEQUENCE "java.lang.CharSequence":;
    ITERABLE "java.lang.Iterable":;
    BOOLEAN "java.lang.Boolean": COMPARABLE;
    NUMBER "java.lang.Number":;
    BYTE "java.lang.Byte": NUMBER COMPARABLE;
    SHORT "java.lang.Short": NUMBER COMPARABLE;
    CHARACTER "java.lang.Character": COMPARABLE;
    INTEGER "java.lang.Integer": NUMBER COMPARABLE;
    LONG "java.lang.Long": NUMBER COMPARABLE;
    FLOAT "java.lang.Float": NUMBER COMPARABLE;
    DOUBLE "java.lang.Double": NUMBER COMPARABLE;
    STRING "java.lang.String": COMPARABLE CHAR_SEQUENCE;
    STRING_BUILDER "java.lang.StringBuilder": CHAR_SEQUENCE;
    STRING_BUFFER "java.lang.StringBuffer": CHAR_SEQUENCE;
    MATH "java.lang.Math":;
    STRICT_MATH "java.lang.StrictMath":;
    SYSTEM "java.lang.System":;
    ENUM "java.lang.Enum": COMPARABLE;

    // Exceptions. Errors are not exceptions, so scripts cannot catch them.
    ERROR "java.lang.Error":;
    PAINLESS_ERROR "org.elasticsearch.painless.PainlessError": ERROR;
    STACK_OVERFLOW "java.lang.StackOverflowError": ERROR;
    PAINLESS_EXPLAIN "org.elasticsearch.painless.PainlessExplainError": ERROR;
    CIRCUIT_BREAKING "org.elasticsearch.common.breaker.CircuitBreakingException": ERROR;
    TASK_CANCELLED "org.elasticsearch.tasks.TaskCancelledException": ERROR;
    // That of a runtime field. Caught, it could be made to fail again and
    // again, each time with limits of its own.
    SCRIPT_EXCEPTION "org.elasticsearch.script.ScriptException": ERROR;
    EXCEPTION "java.lang.Exception":;
    RUNTIME_EXCEPTION "java.lang.RuntimeException": EXCEPTION;
    ILLEGAL_ARGUMENT "java.lang.IllegalArgumentException": RUNTIME_EXCEPTION;
    ILLEGAL_STATE "java.lang.IllegalStateException": RUNTIME_EXCEPTION;
    CLASS_CAST "java.lang.ClassCastException": RUNTIME_EXCEPTION;
    NULL_POINTER "java.lang.NullPointerException": RUNTIME_EXCEPTION;
    ARITHMETIC "java.lang.ArithmeticException": RUNTIME_EXCEPTION;
    INDEX_OUT_OF_BOUNDS "java.lang.IndexOutOfBoundsException": RUNTIME_EXCEPTION;
    STRING_INDEX "java.lang.StringIndexOutOfBoundsException": INDEX_OUT_OF_BOUNDS;
    ARRAY_INDEX "java.lang.ArrayIndexOutOfBoundsException": INDEX_OUT_OF_BOUNDS;
    NEGATIVE_ARRAY_SIZE "java.lang.NegativeArraySizeException": RUNTIME_EXCEPTION;
    ARRAY_STORE "java.lang.ArrayStoreException": RUNTIME_EXCEPTION;
    NUMBER_FORMAT "java.lang.NumberFormatException": ILLEGAL_ARGUMENT;
    UNSUPPORTED "java.lang.UnsupportedOperationException": RUNTIME_EXCEPTION;
    CLONE_NOT_SUPPORTED "java.lang.CloneNotSupportedException": EXCEPTION;
    INTERRUPTED "java.lang.InterruptedException": EXCEPTION;
    REFLECTIVE_OPERATION "java.lang.ReflectiveOperationException": EXCEPTION;
    CLASS_NOT_FOUND "java.lang.ClassNotFoundException": REFLECTIVE_OPERATION;
    NO_SUCH_FIELD "java.lang.NoSuchFieldException": REFLECTIVE_OPERATION;
    NO_SUCH_METHOD "java.lang.NoSuchMethodException": REFLECTIVE_OPERATION;
    CONCURRENT_MODIFICATION "java.util.ConcurrentModificationException": RUNTIME_EXCEPTION;
    NO_SUCH_ELEMENT "java.util.NoSuchElementException": RUNTIME_EXCEPTION;
    EMPTY_STACK "java.util.EmptyStackException": RUNTIME_EXCEPTION;
    ILLEGAL_FORMAT "java.util.IllegalFormatException": ILLEGAL_ARGUMENT;
    UNKNOWN_FORMAT "java.util.UnknownFormatConversionException": ILLEGAL_FORMAT;
    MISSING_FORMAT_ARGUMENT "java.util.MissingFormatArgumentException": ILLEGAL_FORMAT;
    ILLEGAL_FORMAT_CONVERSION "java.util.IllegalFormatConversionException": ILLEGAL_FORMAT;
    ILLEGAL_FORMAT_PRECISION "java.util.IllegalFormatPrecisionException": ILLEGAL_FORMAT;
    ILLEGAL_FORMAT_FLAGS "java.util.IllegalFormatFlagsException": ILLEGAL_FORMAT;
    MISSING_FORMAT_WIDTH "java.util.MissingFormatWidthException": ILLEGAL_FORMAT;
    FORMAT_FLAGS_MISMATCH "java.util.FormatFlagsConversionMismatchException": ILLEGAL_FORMAT;
    WRONG_METHOD_TYPE "java.lang.invoke.WrongMethodTypeException": RUNTIME_EXCEPTION;
    PATTERN_SYNTAX "java.util.regex.PatternSyntaxException": ILLEGAL_ARGUMENT;
    DATE_TIME "java.time.DateTimeException": RUNTIME_EXCEPTION;
    DATE_TIME_PARSE "java.time.format.DateTimeParseException": DATE_TIME;
    ZONE_RULES "java.time.zone.ZoneRulesException": DATE_TIME;
    UNSUPPORTED_TEMPORAL "java.time.temporal.UnsupportedTemporalTypeException": DATE_TIME;
    PARSE_EXCEPTION "java.text.ParseException": EXCEPTION;
    ES_PARSE "org.elasticsearch.ElasticsearchParseException": RUNTIME_EXCEPTION;
    MUSTACHE "com.github.mustachejava.MustacheException": RUNTIME_EXCEPTION;
    MUSTACHE_NOT_FOUND "com.github.mustachejava.MustacheNotFoundException": MUSTACHE;
    SIZE_LIMIT "org.elasticsearch.common.text.SizeLimitingStringWriter$SizeLimitExceededException": ILLEGAL_STATE;
    X_CONTENT_PARSE "org.elasticsearch.xcontent.XContentParseException": ILLEGAL_ARGUMENT;
    X_CONTENT_EOF "org.elasticsearch.xcontent.XContentEOFException": X_CONTENT_PARSE;
    JSON_PARSE "com.fasterxml.jackson.core.JsonParseException": RUNTIME_EXCEPTION;
    JSON_EOF "com.fasterxml.jackson.core.JsonEOFException": JSON_PARSE;

    // Collections.
    ITERATOR "java.util.Iterator":;
    LIST_ITERATOR "java.util.ListIterator": ITERATOR;
    PRIMITIVE_ITERATOR "java.util.PrimitiveIterator": ITERATOR;
    SPLITERATOR "java.util.Spliterator":;
    COLLECTION "java.util.Collection": ITERABLE;
    LIST "java.util.List": COLLECTION;
    QUEUE "java.util.Queue": COLLECTION;
    DEQUE "java.util.Deque": QUEUE;
    SET "java.util.Set": COLLECTION;
    SORTED_SET "java.util.SortedSet": SET;
    NAVIGABLE_SET "java.util.NavigableSet": SORTED_SET;
    ARRAY_LIST "java.util.ArrayList": LIST;
    LINKED_LIST "java.util.LinkedList": LIST DEQUE;
    VECTOR "java.util.Vector": LIST;
    STACK "java.util.Stack": VECTOR;
    ARRAY_DEQUE "java.util.ArrayDeque": DEQUE;
    PRIORITY_QUEUE "java.util.PriorityQueue": QUEUE;
    HASH_SET "java.util.HashSet": SET;
    LINKED_HASH_SET "java.util.LinkedHashSet": HASH_SET;
    TREE_SET "java.util.TreeSet": NAVIGABLE_SET;
    MAP "java.util.Map":;
    SORTED_MAP "java.util.SortedMap": MAP;
    NAVIGABLE_MAP "java.util.NavigableMap": SORTED_MAP;
    HASH_MAP "java.util.HashMap": MAP;
    LINKED_HASH_MAP "java.util.LinkedHashMap": HASH_MAP;
    TREE_MAP "java.util.TreeMap": NAVIGABLE_MAP;
    MAP_ENTRY "java.util.Map$Entry":;
    SIMPLE_ENTRY "java.util.AbstractMap$SimpleEntry": MAP_ENTRY;
    SIMPLE_IMMUTABLE_ENTRY "java.util.AbstractMap$SimpleImmutableEntry": MAP_ENTRY;
    // Names scripts only see in messages.
    ARRAYS_LIST "java.util.Arrays$ArrayList": LIST;
    IMMUTABLE_LIST "java.util.Collections$UnmodifiableList": LIST;
    IMMUTABLE_MAP "java.util.Collections$UnmodifiableMap": MAP;
    IMMUTABLE_SET "java.util.Collections$UnmodifiableSet": SET;
    CONTEXT_MAP "org.elasticsearch.script.CtxMap": MAP;
    MAP_KEYS "java.util.HashMap$KeySet": SET;
    MAP_VALUES "java.util.HashMap$Values": COLLECTION;
    MAP_ENTRIES "java.util.HashMap$EntrySet": SET;
    MAP_NODE "java.util.HashMap$Node": MAP_ENTRY;

    ARRAYS "java.util.Arrays":;
    COLLECTIONS "java.util.Collections":;
    OBJECTS "java.util.Objects":;
    COMPARATOR "java.util.Comparator":;
    OPTIONAL "java.util.Optional":;
    OPTIONAL_INT "java.util.OptionalInt":;
    OPTIONAL_LONG "java.util.OptionalLong":;
    OPTIONAL_DOUBLE "java.util.OptionalDouble":;
    INT_STATISTICS "java.util.IntSummaryStatistics":;
    LONG_STATISTICS "java.util.LongSummaryStatistics":;
    DOUBLE_STATISTICS "java.util.DoubleSummaryStatistics":;
    BASE64 "java.util.Base64":;
    BASE64_ENCODER "java.util.Base64$Encoder":;
    BASE64_DECODER "java.util.Base64$Decoder":;
    RANDOM "java.util.Random":;
    STRING_JOINER "java.util.StringJoiner":;
    STRING_TOKENIZER "java.util.StringTokenizer":;
    UUID "java.util.UUID": COMPARABLE;
    LOCALE "java.util.Locale":;
    DATE "java.util.Date": COMPARABLE;
    TIME_ZONE "java.util.TimeZone":;

    BASE_STREAM "java.util.stream.BaseStream":;
    STREAM "java.util.stream.Stream": BASE_STREAM;
    INT_STREAM "java.util.stream.IntStream": BASE_STREAM;
    LONG_STREAM "java.util.stream.LongStream": BASE_STREAM;
    DOUBLE_STREAM "java.util.stream.DoubleStream": BASE_STREAM;
    COLLECTOR "java.util.stream.Collector":;
    COLLECTORS "java.util.stream.Collectors":;

    PATTERN "java.util.regex.Pattern":;
    MATCHER "java.util.regex.Matcher":;

    BIG_INTEGER "java.math.BigInteger": NUMBER COMPARABLE;
    BIG_DECIMAL "java.math.BigDecimal": NUMBER COMPARABLE;
    MATH_CONTEXT "java.math.MathContext":;
    ROUNDING_MODE "java.math.RoundingMode": ENUM;
    NUMBER_FORMATTER "java.text.NumberFormat":;
    DECIMAL_FORMAT "java.text.DecimalFormat": NUMBER_FORMATTER;
    DECIMAL_SYMBOLS "java.text.DecimalFormatSymbols":;
    DATE_FORMAT "java.text.DateFormat":;
    SIMPLE_DATE_FORMAT "java.text.SimpleDateFormat": DATE_FORMAT;

    // Time.
    TEMPORAL_ACCESSOR "java.time.temporal.TemporalAccessor":;
    TEMPORAL "java.time.temporal.Temporal": TEMPORAL_ACCESSOR;
    TEMPORAL_ADJUSTER "java.time.temporal.TemporalAdjuster":;
    TEMPORAL_ADJUSTERS "java.time.temporal.TemporalAdjusters":;
    TEMPORAL_AMOUNT "java.time.temporal.TemporalAmount":;
    TEMPORAL_FIELD "java.time.temporal.TemporalField":;
    TEMPORAL_UNIT "java.time.temporal.TemporalUnit":;
    CHRONO_FIELD "java.time.temporal.ChronoField": TEMPORAL_FIELD ENUM;
    CHRONO_UNIT "java.time.temporal.ChronoUnit": TEMPORAL_UNIT ENUM;
    ISO_FIELDS "java.time.temporal.IsoFields":;
    VALUE_RANGE "java.time.temporal.ValueRange":;
    WEEK_FIELDS "java.time.temporal.WeekFields":;
    CHRONO_LOCAL_DATE "java.time.chrono.ChronoLocalDate": TEMPORAL TEMPORAL_ADJUSTER COMPARABLE;
    CHRONO_LOCAL_DATE_TIME "java.time.chrono.ChronoLocalDateTime": TEMPORAL TEMPORAL_ADJUSTER COMPARABLE;
    CHRONO_ZONED_DATE_TIME "java.time.chrono.ChronoZonedDateTime": TEMPORAL COMPARABLE;
    LOCAL_DATE "java.time.LocalDate": CHRONO_LOCAL_DATE;
    LOCAL_TIME "java.time.LocalTime": TEMPORAL TEMPORAL_ADJUSTER COMPARABLE;
    LOCAL_DATE_TIME "java.time.LocalDateTime": CHRONO_LOCAL_DATE_TIME;
    ZONED_DATE_TIME "java.time.ZonedDateTime": CHRONO_ZONED_DATE_TIME;
    OFFSET_DATE_TIME "java.time.OffsetDateTime": TEMPORAL TEMPORAL_ADJUSTER COMPARABLE;
    INSTANT "java.time.Instant": TEMPORAL TEMPORAL_ADJUSTER COMPARABLE;
    YEAR "java.time.Year": TEMPORAL TEMPORAL_ADJUSTER COMPARABLE;
    YEAR_MONTH "java.time.YearMonth": TEMPORAL TEMPORAL_ADJUSTER COMPARABLE;
    DURATION "java.time.Duration": TEMPORAL_AMOUNT COMPARABLE;
    PERIOD "java.time.Period": TEMPORAL_AMOUNT;
    DAY_OF_WEEK "java.time.DayOfWeek": TEMPORAL_ACCESSOR TEMPORAL_ADJUSTER ENUM;
    MONTH "java.time.Month": TEMPORAL_ACCESSOR TEMPORAL_ADJUSTER ENUM;
    ZONE_ID "java.time.ZoneId":;
    ZONE_OFFSET "java.time.ZoneOffset": ZONE_ID TEMPORAL_ACCESSOR COMPARABLE;
    DATE_TIME_FORMATTER "java.time.format.DateTimeFormatter":;
    TEXT_STYLE "java.time.format.TextStyle": ENUM;
    RULES "java.time.zone.ZoneRules":;

    // Functional interfaces.
    FUNCTION "java.util.function.Function":;
    BI_FUNCTION "java.util.function.BiFunction":;
    UNARY_OPERATOR "java.util.function.UnaryOperator": FUNCTION;
    BINARY_OPERATOR "java.util.function.BinaryOperator": BI_FUNCTION;
    PREDICATE "java.util.function.Predicate":;
    BI_PREDICATE "java.util.function.BiPredicate":;
    CONSUMER "java.util.function.Consumer":;
    BI_CONSUMER "java.util.function.BiConsumer":;
    SUPPLIER "java.util.function.Supplier":;
    BOOLEAN_SUPPLIER "java.util.function.BooleanSupplier":;
    INT_SUPPLIER "java.util.function.IntSupplier":;
    LONG_SUPPLIER "java.util.function.LongSupplier":;
    DOUBLE_SUPPLIER "java.util.function.DoubleSupplier":;
    INT_FUNCTION "java.util.function.IntFunction":;
    LONG_FUNCTION "java.util.function.LongFunction":;
    DOUBLE_FUNCTION "java.util.function.DoubleFunction":;
    TO_INT_FUNCTION "java.util.function.ToIntFunction":;
    TO_LONG_FUNCTION "java.util.function.ToLongFunction":;
    TO_DOUBLE_FUNCTION "java.util.function.ToDoubleFunction":;
    TO_INT_BI_FUNCTION "java.util.function.ToIntBiFunction":;
    TO_LONG_BI_FUNCTION "java.util.function.ToLongBiFunction":;
    TO_DOUBLE_BI_FUNCTION "java.util.function.ToDoubleBiFunction":;
    INT_PREDICATE "java.util.function.IntPredicate":;
    LONG_PREDICATE "java.util.function.LongPredicate":;
    DOUBLE_PREDICATE "java.util.function.DoublePredicate":;
    INT_CONSUMER "java.util.function.IntConsumer":;
    LONG_CONSUMER "java.util.function.LongConsumer":;
    DOUBLE_CONSUMER "java.util.function.DoubleConsumer":;
    INT_UNARY_OPERATOR "java.util.function.IntUnaryOperator":;
    LONG_UNARY_OPERATOR "java.util.function.LongUnaryOperator":;
    DOUBLE_UNARY_OPERATOR "java.util.function.DoubleUnaryOperator":;
    INT_BINARY_OPERATOR "java.util.function.IntBinaryOperator":;
    LONG_BINARY_OPERATOR "java.util.function.LongBinaryOperator":;
    DOUBLE_BINARY_OPERATOR "java.util.function.DoubleBinaryOperator":;
    INT_TO_LONG_FUNCTION "java.util.function.IntToLongFunction":;
    INT_TO_DOUBLE_FUNCTION "java.util.function.IntToDoubleFunction":;
    LONG_TO_INT_FUNCTION "java.util.function.LongToIntFunction":;
    LONG_TO_DOUBLE_FUNCTION "java.util.function.LongToDoubleFunction":;
    DOUBLE_TO_INT_FUNCTION "java.util.function.DoubleToIntFunction":;
    DOUBLE_TO_LONG_FUNCTION "java.util.function.DoubleToLongFunction":;
    OBJ_INT_CONSUMER "java.util.function.ObjIntConsumer":;
    OBJ_LONG_CONSUMER "java.util.function.ObjLongConsumer":;
    OBJ_DOUBLE_CONSUMER "java.util.function.ObjDoubleConsumer":;

    // Elasticsearch's own.
    GEO_POINT "org.elasticsearch.common.geo.GeoPoint":;
    GEO_BOX "org.elasticsearch.common.geo.GeoBoundingBox":;
    BYTES_REF "org.apache.lucene.util.BytesRef":;
    BYTE_BUFFER "java.nio.ByteBuffer":;
    IP_ADDRESS "org.elasticsearch.script.field.IPAddress":;
    DENSE_VECTOR "org.elasticsearch.script.field.vectors.DenseVector":;
    DOC_LONGS "org.elasticsearch.index.fielddata.ScriptDocValues$Longs": LIST;
    DOC_DOUBLES "org.elasticsearch.index.fielddata.ScriptDocValues$Doubles": LIST;
    DOC_BOOLEANS "org.elasticsearch.index.fielddata.ScriptDocValues$Booleans": LIST;
    DOC_DATES "org.elasticsearch.index.fielddata.ScriptDocValues$Dates": LIST;
    DOC_STRINGS "org.elasticsearch.index.fielddata.ScriptDocValues$Strings": LIST;
    DOC_BYTES "org.elasticsearch.index.fielddata.ScriptDocValues$BytesRefs": LIST;
    DOC_GEO_POINTS "org.elasticsearch.index.fielddata.ScriptDocValues$GeoPoints": LIST;
    DOC_VECTOR "org.elasticsearch.index.mapper.vectors.DenseVectorScriptDocValues": LIST;
    FIELD "org.elasticsearch.script.field.Field": ITERABLE;
    LONG_FIELD "org.elasticsearch.script.field.LongDocValuesField": FIELD;
    INTEGER_FIELD "org.elasticsearch.script.field.IntegerDocValuesField": FIELD;
    SHORT_FIELD "org.elasticsearch.script.field.ShortDocValuesField": FIELD;
    BYTE_FIELD "org.elasticsearch.script.field.ByteDocValuesField": FIELD;
    UNSIGNED_LONG_FIELD "org.elasticsearch.xpack.unsignedlong.UnsignedLongDocValuesField": FIELD;
    DOUBLE_FIELD "org.elasticsearch.script.field.DoubleDocValuesField": FIELD;
    FLOAT_FIELD "org.elasticsearch.script.field.FloatDocValuesField": FIELD;
    HALF_FLOAT_FIELD "org.elasticsearch.script.field.HalfFloatDocValuesField": FIELD;
    SCALED_FLOAT_FIELD "org.elasticsearch.script.field.ScaledFloatDocValuesField": FIELD;
    BOOLEAN_FIELD "org.elasticsearch.script.field.BooleanDocValuesField": FIELD;
    DATE_FIELD "org.elasticsearch.script.field.DateMillisDocValuesField": FIELD;
    DATE_NANOS_FIELD "org.elasticsearch.script.field.DateNanosDocValuesField": FIELD;
    KEYWORD_FIELD "org.elasticsearch.script.field.KeywordDocValuesField": FIELD;
    IP_FIELD "org.elasticsearch.script.field.IpDocValuesField": FIELD;
    BINARY_FIELD "org.elasticsearch.script.field.BinaryDocValuesField": FIELD;
    GEO_POINT_FIELD "org.elasticsearch.script.field.GeoPointDocValuesField": FIELD;
    DENSE_VECTOR_FIELD "org.elasticsearch.script.field.vectors.DenseVectorDocValuesField": FIELD;
    EMPTY_FIELD "org.elasticsearch.script.field.EmptyField": FIELD;
    WRITE_FIELD "org.elasticsearch.script.field.WriteField": FIELD;
    SOURCE_FIELD "org.elasticsearch.script.field.SourceMapField": FIELD;
    NESTED_DOCUMENT "org.elasticsearch.script.field.NestedDocument":;
    METADATA "org.elasticsearch.script.Metadata":;
    BY_QUERY_METADATA "org.elasticsearch.script.Metadata":;
    REINDEX_METADATA "org.elasticsearch.script.Metadata":;
    INGEST_METADATA "org.elasticsearch.script.Metadata":;
    DOC_LOOKUP "org.elasticsearch.search.lookup.LeafDocLookup": MAP;
    FIELD_LOOKUP "org.elasticsearch.search.lookup.FieldLookup":;
    FIELDS_LOOKUP "org.elasticsearch.search.lookup.LeafStoredFieldsLookup": MAP;
    TERM_STATS "org.elasticsearch.script.ScriptTermStats":;
    STATS_SUMMARY "org.elasticsearch.script.StatsSummary":;
    MOVING_FUNCTIONS "org.elasticsearch.search.aggregations.pipeline.MovingFunctions":;
    SIMILARITY_QUERY "org.elasticsearch.index.similarity.ScriptedSimilarity$Query":;
    SIMILARITY_FIELD "org.elasticsearch.index.similarity.ScriptedSimilarity$Field":;
    SIMILARITY_TERM "org.elasticsearch.index.similarity.ScriptedSimilarity$Term":;
    SIMILARITY_DOC "org.elasticsearch.index.similarity.ScriptedSimilarity$Doc":;
    INTERVAL "org.elasticsearch.index.query.IntervalFilterScript$Interval":;
    TOKEN "org.elasticsearch.analysis.common.AnalysisPredicateScript$Token":;
    GROUP_EXTRACTOR "org.elasticsearch.runtimefields.NamedGroupExtractor":;
    PROCESSORS "org.elasticsearch.ingest.common.Processors":;
    JSON "org.elasticsearch.painless.api.Json":;
    CIDR "org.elasticsearch.painless.api.CIDR":;
    DEBUG "org.elasticsearch.painless.api.Debug":;

    // Functions that scripts call by their bare names, by where they are known.
    DOC_FUNCTIONS "functions.doc":;
    SCORE_FUNCTIONS "functions.score":;
    WRITE_FUNCTIONS "functions.write":;
    SOURCE_FUNCTIONS "functions.source":;
    UPDATE_FUNCTIONS "functions.update":;
    BY_QUERY_FUNCTIONS "functions.by_query":;
    REINDEX_FUNCTIONS "functions.reindex":;
    INGEST_FUNCTIONS "functions.ingest":;
    GROK_FUNCTIONS "functions.grok":;
    EMIT_BOOLEAN "functions.emit.boolean":;
    EMIT_DATE "functions.emit.date":;
    EMIT_DOUBLE "functions.emit.double":;
    EMIT_LONG "functions.emit.long":;
    EMIT_STRING "functions.emit.string":;
    EMIT_GEOMETRY "functions.emit.geometry":;
    EMIT_POINT "functions.emit.point":;
    EMIT_COMPOSITE "functions.emit.composite":;
}

impl ClassId {
    pub fn name(self) -> &'static str {
        CLASSES[self.0 as usize].0
    }

    pub fn parents(self) -> &'static [ClassId] {
        CLASSES[self.0 as usize].1
    }

    /// Whether a value of this class can stand where `other` is wanted.
    pub fn is_a(self, other: ClassId) -> bool {
        self == other || other == OBJECT || self.parents().iter().any(|p| p.is_a(other))
    }

    pub fn is_interface(self) -> bool {
        INTERFACES.contains(&self) || self.name().starts_with("java.util.function.")
    }

    pub fn all() -> impl Iterator<Item = ClassId> {
        (0..CLASSES.len() as u16).map(ClassId)
    }
}

/// Both `java.util.Map$Entry` as `java.util.Map.Entry` and as `Map.Entry`.
/// Classes that exist only behind others have no name scripts could write.
static BY_NAME: LazyLock<HashMap<String, ClassId>> = LazyLock::new(|| {
    let mut names = HashMap::new();
    for id in ClassId::all() {
        if !HIDDEN.contains(&id) {
            let full = id.name().replace('$', ".");
            let simple = id.name().rsplit('.').next().unwrap_or_default().replace('$', ".");
            names.insert(full, id);
            names.insert(simple, id);
        }
    }
    names
});

const INTERFACES: &[ClassId] = &[
    COMPARABLE,
    CHAR_SEQUENCE,
    ITERABLE,
    ITERATOR,
    LIST_ITERATOR,
    PRIMITIVE_ITERATOR,
    SPLITERATOR,
    COLLECTION,
    LIST,
    QUEUE,
    DEQUE,
    SET,
    SORTED_SET,
    NAVIGABLE_SET,
    MAP,
    SORTED_MAP,
    NAVIGABLE_MAP,
    MAP_ENTRY,
    COMPARATOR,
    BASE_STREAM,
    STREAM,
    INT_STREAM,
    LONG_STREAM,
    DOUBLE_STREAM,
    COLLECTOR,
    TEMPORAL_ACCESSOR,
    TEMPORAL,
    TEMPORAL_ADJUSTER,
    TEMPORAL_AMOUNT,
    TEMPORAL_FIELD,
    TEMPORAL_UNIT,
    CHRONO_LOCAL_DATE,
    CHRONO_LOCAL_DATE_TIME,
    CHRONO_ZONED_DATE_TIME,
    FIELD,
    DENSE_VECTOR,
];

const HIDDEN: &[ClassId] = &[
    ERROR,
    PAINLESS_ERROR,
    STACK_OVERFLOW,
    PAINLESS_EXPLAIN,
    CIRCUIT_BREAKING,
    TASK_CANCELLED,
    SCRIPT_EXCEPTION,
    WRONG_METHOD_TYPE,
    PATTERN_SYNTAX,
    ES_PARSE,
    MUSTACHE,
    MUSTACHE_NOT_FOUND,
    SIZE_LIMIT,
    X_CONTENT_PARSE,
    X_CONTENT_EOF,
    JSON_PARSE,
    JSON_EOF,
    ARRAYS_LIST,
    IMMUTABLE_LIST,
    IMMUTABLE_MAP,
    IMMUTABLE_SET,
    CONTEXT_MAP,
    MAP_KEYS,
    MAP_VALUES,
    MAP_ENTRIES,
    MAP_NODE,
    DOC_LOOKUP,
    FIELDS_LOOKUP,
    DOC_FUNCTIONS,
    SCORE_FUNCTIONS,
    WRITE_FUNCTIONS,
    SOURCE_FUNCTIONS,
    GROK_FUNCTIONS,
    EMIT_BOOLEAN,
    EMIT_DATE,
    EMIT_DOUBLE,
    EMIT_LONG,
    EMIT_STRING,
    EMIT_POINT,
    EMIT_COMPOSITE,
    EMIT_GEOMETRY,
    BY_QUERY_METADATA,
    REINDEX_METADATA,
    INGEST_METADATA,
    UPDATE_FUNCTIONS,
    BY_QUERY_FUNCTIONS,
    REINDEX_FUNCTIONS,
    INGEST_FUNCTIONS,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Base {
    Void,
    /// A type only known when the script runs.
    Def,
    Boolean,
    Byte,
    Short,
    Char,
    Int,
    Long,
    Float,
    Double,
    Class(ClassId),
}

/// A static type: a base type, or an array of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Ty {
    pub base: Base,
    pub dims: u8,
}

macro_rules! simple_types {
    ($($name:ident $base:ident)*) => { $(pub(crate) const $name: Ty = Ty { base: Base::$base, dims: 0 };)* };
}

/// The types themselves, apart from the boxed classes of similar names.
pub(crate) mod ty {
    use super::{Base, ClassId, Ty};
    simple_types! { VOID Void DEF Def BOOL Boolean BYTE Byte SHORT Short CHAR Char INT Int LONG Long FLOAT Float DOUBLE Double }

    pub(crate) const fn class(id: ClassId) -> Ty {
        Ty { base: Base::Class(id), dims: 0 }
    }

    pub(crate) const OBJECT: Ty = class(super::OBJECT);
    pub(crate) const STRING: Ty = class(super::STRING);
}

impl Ty {
    pub fn named(name: &str, dims: u8) -> Option<Ty> {
        let base = match name {
            "void" => Base::Void,
            "def" => Base::Def,
            "boolean" => Base::Boolean,
            "byte" => Base::Byte,
            "short" => Base::Short,
            "char" => Base::Char,
            "int" => Base::Int,
            "long" => Base::Long,
            "float" => Base::Float,
            "double" => Base::Double,
            _ => Base::Class(*BY_NAME.get(name)?),
        };
        Some(Ty { base, dims })
    }

    /// Whether scripts could write the name of the type.
    pub fn is_nameable(self) -> bool {
        !matches!(self.base, Base::Class(id) if HIDDEN.contains(&id))
    }

    pub fn is_primitive(self) -> bool {
        self.dims == 0 && !matches!(self.base, Base::Class(_) | Base::Def | Base::Void)
    }

    pub fn is_numeric(self) -> bool {
        self.is_primitive() && self.base != Base::Boolean
    }

    pub fn is_def(self) -> bool {
        self == ty::DEF
    }

    pub fn is_void(self) -> bool {
        self == ty::VOID
    }

    pub fn is_reference(self) -> bool {
        !self.is_primitive() && !self.is_void()
    }

    /// The class of a value that is not an array, primitive or of open type.
    pub fn class(self) -> Option<ClassId> {
        match self.base {
            Base::Class(id) if self.dims == 0 => Some(id),
            _ => None,
        }
    }

    pub fn element(self) -> Ty {
        Ty { base: self.base, dims: self.dims.saturating_sub(1) }
    }

    /// The class that wraps a primitive.
    pub fn boxed(self) -> Ty {
        if !self.is_primitive() {
            return self;
        }
        ty::class(match self.base {
            Base::Boolean => BOOLEAN,
            Base::Byte => BYTE,
            Base::Short => SHORT,
            Base::Char => CHARACTER,
            Base::Int => INTEGER,
            Base::Long => LONG,
            Base::Float => FLOAT,
            _ => DOUBLE,
        })
    }

    /// The primitive in a wrapping class.
    pub fn unboxed(self) -> Ty {
        match self.class() {
            Some(BOOLEAN) => ty::BOOL,
            Some(BYTE) => ty::BYTE,
            Some(SHORT) => ty::SHORT,
            Some(CHARACTER) => ty::CHAR,
            Some(INTEGER) => ty::INT,
            Some(LONG) => ty::LONG,
            Some(FLOAT) => ty::FLOAT,
            Some(DOUBLE) => ty::DOUBLE,
            _ => self,
        }
    }

    /// The name Java itself uses for the class: `[I` for an array of `int`.
    pub fn binary_name(self) -> String {
        let code = match self.base {
            _ if self.dims == 0 => return self.to_string(),
            Base::Boolean => "Z".to_string(),
            Base::Byte => "B".to_string(),
            Base::Short => "S".to_string(),
            Base::Char => "C".to_string(),
            Base::Int => "I".to_string(),
            Base::Long => "J".to_string(),
            Base::Float => "F".to_string(),
            Base::Double => "D".to_string(),
            Base::Class(id) => format!("L{};", id.name()),
            _ => "Ljava.lang.Object;".to_string(),
        };
        "[".repeat(self.dims as usize) + &code
    }

    /// The type as Java describes a class: `interface java.util.List`.
    pub fn in_java(self) -> String {
        match self.class() {
            _ if self.is_primitive() => self.to_string(),
            Some(id) if id.is_interface() => format!("interface {}", id.name()),
            Some(id) => format!("class {}", id.name()),
            None => format!("class {}", self.binary_name()),
        }
    }

    /// Whether a value of static type `self` is always one of `wanted`.
    pub fn is_a(self, wanted: Ty) -> bool {
        if self == wanted {
            return true;
        }
        match (self.base, wanted.base) {
            _ if self.is_primitive() || wanted.is_primitive() => false,
            (_, Base::Class(OBJECT)) => self.dims >= wanted.dims,
            (Base::Class(a), Base::Class(b)) => self.dims == wanted.dims && a.is_a(b),
            _ => false,
        }
    }
}

impl std::fmt::Display for Ty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self.base {
            Base::Void => "void",
            Base::Def => "def",
            Base::Boolean => "boolean",
            Base::Byte => "byte",
            Base::Short => "short",
            Base::Char => "char",
            Base::Int => "int",
            Base::Long => "long",
            Base::Float => "float",
            Base::Double => "double",
            Base::Class(id) => {
                return write!(f, "{}{}", id.name().replace('$', "."), "[]".repeat(self.dims as usize));
            }
        };
        write!(f, "{name}{}", "[]".repeat(self.dims as usize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parents_come_first_and_names_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for id in ClassId::all() {
            assert!(id.parents().iter().all(|p| *p < id), "{} is listed before a parent", id.name());
            // What `metadata()` returns has other methods in every context.
            let new = seen.insert(id.name()) || id.name().ends_with(".Metadata");
            assert!(new, "{} is listed twice", id.name());
        }
    }

    #[test]
    fn types_have_long_and_short_names() {
        assert_eq!(Ty::named("Map.Entry", 0), Some(ty::class(MAP_ENTRY)));
        assert_eq!(Ty::named("java.util.List", 1).unwrap().to_string(), "java.util.List[]");
        assert_eq!(Ty::named("NoSuch", 0), None);
    }

    #[test]
    fn classes_stand_for_their_parents() {
        assert!(LINKED_HASH_MAP.is_a(MAP));
        assert!(!MAP.is_a(LINKED_HASH_MAP));
        assert!(LINKED_LIST.is_a(ITERABLE));
    }
}
