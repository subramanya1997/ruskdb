//! The field types a mapping can declare.

use crate::{Error, Problem, Result};

/// How values are held in the index. Several declared types share one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldType {
    /// Tokenized, scored full text.
    Text,
    /// Exact-match string, usable for sorting and aggregations.
    Keyword,
    Long,
    UnsignedLong,
    Double,
    Boolean,
    /// Nanoseconds since the epoch.
    Date,
    Ip,
    /// Bytes, in documents as base64.
    Binary,
    /// All between two values, see [`Kind::ends`].
    Range,
    /// Places on the earth.
    Point,
    /// Places on a flat map.
    Place,
    /// Shapes on the earth or on a flat map.
    Shape,
}

impl FieldType {
    /// Whether it says where something is.
    pub fn is_geometry(self) -> bool {
        matches!(self, FieldType::Point | FieldType::Place | FieldType::Shape)
    }
}

macro_rules! kinds {
    ($($variant:ident $name:literal,)*) => {
        /// A field type as a mapping names it.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Kind { $($variant,)* }

        impl Kind {
            pub fn name(self) -> &'static str {
                match self { $(Kind::$variant => $name,)* }
            }

            fn named(name: &str) -> Option<Self> {
                match name { $($name => Some(Kind::$variant),)* _ => None }
            }
        }
    };
}

kinds! {
    Object "object",
    Nested "nested",
    Text "text",
    MatchOnlyText "match_only_text",
    SearchAsYouType "search_as_you_type",
    AnnotatedText "annotated_text",
    SemanticText "semantic_text",
    Keyword "keyword",
    ConstantKeyword "constant_keyword",
    CountedKeyword "counted_keyword",
    Wildcard "wildcard",
    Version "version",
    Long "long",
    Integer "integer",
    Short "short",
    Byte "byte",
    UnsignedLong "unsigned_long",
    Double "double",
    Float "float",
    HalfFloat "half_float",
    ScaledFloat "scaled_float",
    Boolean "boolean",
    Date "date",
    DateNanos "date_nanos",
    Ip "ip",
    Binary "binary",
    TokenCount "token_count",
    Murmur3 "murmur3",
    LongRange "long_range",
    IntegerRange "integer_range",
    DoubleRange "double_range",
    FloatRange "float_range",
    DateRange "date_range",
    IpRange "ip_range",
    Flattened "flattened",
    Alias "alias",
    Passthrough "passthrough",
    Join "join",
    Percolator "percolator",
    Completion "completion",
    DenseVector "dense_vector",
    SparseVector "sparse_vector",
    RankFeature "rank_feature",
    RankFeatures "rank_features",
    RankVectors "rank_vectors",
    GeoPoint "geo_point",
    GeoShape "geo_shape",
    Point "point",
    Shape "shape",
    Histogram "histogram",
    ExponentialHistogram "exponential_histogram",
    AggregateMetricDouble "aggregate_metric_double",
    Lookup "lookup",
}

impl Kind {
    /// The type a mapping means by a name. There is none for what only
    /// runtime fields can be.
    pub fn parse(name: &str) -> Option<Self> {
        Self::named(name).filter(|kind| *kind != Kind::Lookup)
    }

    /// How its values are indexed, for those held as one simple value each.
    pub fn field_type(self) -> Option<FieldType> {
        Some(match self {
            Kind::Text | Kind::MatchOnlyText | Kind::SearchAsYouType => FieldType::Text,
            Kind::Keyword | Kind::Flattened => FieldType::Keyword,
            Kind::Long | Kind::Integer | Kind::Short | Kind::Byte | Kind::TokenCount => FieldType::Long,
            Kind::UnsignedLong => FieldType::UnsignedLong,
            Kind::Double | Kind::Float | Kind::HalfFloat | Kind::ScaledFloat => FieldType::Double,
            Kind::Boolean => FieldType::Boolean,
            Kind::Date | Kind::DateNanos => FieldType::Date,
            Kind::Ip => FieldType::Ip,
            Kind::Binary => FieldType::Binary,
            Kind::GeoPoint => FieldType::Point,
            Kind::Point => FieldType::Place,
            Kind::GeoShape | Kind::Shape => FieldType::Shape,
            kind if kind.ends().is_some() => FieldType::Range,
            _ => return None,
        })
    }

    /// The type of the ends, if the values are ranges.
    pub fn ends(self) -> Option<Kind> {
        Some(match self {
            Kind::IntegerRange => Kind::Integer,
            Kind::LongRange => Kind::Long,
            Kind::FloatRange => Kind::Float,
            Kind::DoubleRange => Kind::Double,
            Kind::DateRange => Kind::Date,
            Kind::IpRange => Kind::Ip,
            _ => return None,
        })
    }

    /// Whether it holds other fields.
    pub fn is_object(self) -> bool {
        matches!(self, Kind::Object | Kind::Nested | Kind::Passthrough)
    }

    /// Whether a field of this type can hold the values that some keys of a
    /// flattened field have.
    pub(crate) fn fits_key(self) -> bool {
        use Kind::*;
        matches!(self, Keyword | ConstantKeyword | Wildcard | Text | Ip | Boolean | Date | DateNanos)
            || (self.is_numeric() && self != TokenCount)
    }

    /// Whether its values can be read from a column unless a mapping says
    /// otherwise.
    pub fn has_column(self) -> bool {
        !matches!(self, Kind::Binary | Kind::Text | Kind::MatchOnlyText | Kind::SearchAsYouType)
    }

    pub fn is_numeric(self) -> bool {
        matches!(self.field_type(), Some(FieldType::Long | FieldType::UnsignedLong | FieldType::Double))
    }

    /// Whether it can tell time series apart.
    pub fn can_be_dimension(self) -> bool {
        matches!(self, Kind::Keyword | Kind::Boolean | Kind::Ip)
            || (self.is_numeric() && !matches!(self, Kind::ScaledFloat | Kind::TokenCount))
    }

    /// The options it may be declared with, besides `type`.
    fn options(self) -> &'static [&'static str] {
        const TEXT: &[&str] = &[
            "analyzer",
            "copy_to",
            "doc_values",
            "eager_global_ordinals",
            "fielddata",
            "fielddata_frequency_filter",
            "fields",
            "index",
            "index_options",
            "index_phrases",
            "index_prefixes",
            "meta",
            "norms",
            "position_increment_gap",
            "search_analyzer",
            "search_quote_analyzer",
            "similarity",
            "store",
            "synthetic_source_keep",
            "term_vector",
        ];
        const RANGE: &[&str] = &[
            "coerce",
            "copy_to",
            "doc_values",
            "fields",
            "format",
            "index",
            "locale",
            "meta",
            "store",
            "synthetic_source_keep",
        ];
        const KEYWORD: &[&str] = &[
            "copy_to",
            "doc_values",
            "eager_global_ordinals",
            "fields",
            "ignore_above",
            "index",
            "index_options",
            "meta",
            "normalizer",
            "normalizer_skip_store_original_value",
            "norms",
            "null_value",
            "on_script_error",
            "script",
            "similarity",
            "split_queries_on_whitespace",
            "store",
            "synthetic_source_keep",
            "time_series_dimension",
        ];
        const NUMBER: &[&str] = &[
            "coerce",
            "copy_to",
            "doc_values",
            "fields",
            "ignore_malformed",
            "index",
            "index_terms",
            "meta",
            "null_value",
            "on_script_error",
            "script",
            "store",
            "synthetic_source_keep",
            "time_series_dimension",
            "time_series_metric",
            "scaling_factor",
        ];
        const DATE: &[&str] = &[
            "copy_to",
            "doc_values",
            "fields",
            "format",
            "ignore_malformed",
            "index",
            "locale",
            "meta",
            "null_value",
            "on_script_error",
            "script",
            "store",
            "synthetic_source_keep",
        ];
        const SIMPLE: &[&str] = &[
            "copy_to",
            "doc_values",
            "fields",
            "ignore_malformed",
            "index",
            "meta",
            "null_value",
            "on_script_error",
            "script",
            "store",
            "synthetic_source_keep",
            "time_series_dimension",
        ];
        match self {
            Kind::Object => &["dynamic", "enabled", "properties", "subobjects", "synthetic_source_keep"],
            Kind::Passthrough => &[
                "dynamic",
                "enabled",
                "priority",
                "properties",
                "synthetic_source_keep",
                "time_series_dimension",
            ],
            Kind::Alias => &["path"],
            Kind::Nested => &[
                "dynamic",
                "enabled",
                "include_in_parent",
                "include_in_root",
                "properties",
                "subobjects",
                "synthetic_source_keep",
            ],
            Kind::Text => TEXT,
            Kind::MatchOnlyText => {
                &["copy_to", "doc_values", "fields", "index", "meta", "synthetic_source_keep"]
            }
            Kind::SearchAsYouType => &[
                "analyzer",
                "copy_to",
                "doc_values",
                "fields",
                "index",
                "index_options",
                "max_shingle_size",
                "meta",
                "norms",
                "search_analyzer",
                "search_quote_analyzer",
                "similarity",
                "store",
                "synthetic_source_keep",
                "term_vector",
            ],
            Kind::TokenCount => &[
                "analyzer",
                "copy_to",
                "doc_values",
                "enable_position_increments",
                "fields",
                "index",
                "meta",
                "null_value",
                "store",
                "synthetic_source_keep",
            ],
            Kind::Keyword => KEYWORD,
            Kind::Flattened => &[
                "depth_limit",
                "doc_values",
                "eager_global_ordinals",
                "ignore_above",
                "index",
                "index_options",
                "meta",
                "null_value",
                "passthrough",
                "preserve_leaf_arrays",
                "similarity",
                "split_queries_on_whitespace",
                "synthetic_source_keep",
                "time_series_dimensions",
            ],
            Kind::Date | Kind::DateNanos => DATE,
            Kind::Boolean | Kind::Ip => SIMPLE,
            Kind::Binary => &["copy_to", "doc_values", "fields", "meta", "store", "synthetic_source_keep"],
            Kind::ConstantKeyword => &["copy_to", "fields", "meta", "synthetic_source_keep", "value"],
            Kind::DenseVector => &[
                "copy_to",
                "dims",
                "element_type",
                "fields",
                "index",
                "index_options",
                "meta",
                "similarity",
                "synthetic_source_keep",
            ],
            Kind::SparseVector => {
                &["copy_to", "fields", "index_options", "meta", "store", "synthetic_source_keep"]
            }
            Kind::Completion => &[
                "analyzer",
                "contexts",
                "copy_to",
                "fields",
                "max_input_len",
                "max_input_length",
                "meta",
                "preserve_position_increments",
                "preserve_separators",
                "search_analyzer",
            ],
            Kind::RankFeature => {
                &["copy_to", "fields", "meta", "null_value", "positive_score_impact", "synthetic_source_keep"]
            }
            Kind::RankFeatures => {
                &["copy_to", "fields", "meta", "positive_score_impact", "synthetic_source_keep"]
            }
            Kind::GeoPoint => &[
                "copy_to",
                "doc_values",
                "fields",
                "ignore_malformed",
                "ignore_z_value",
                "index",
                "meta",
                "null_value",
                "on_script_error",
                "script",
                "store",
                "synthetic_source_keep",
                "time_series_dimension",
                "time_series_metric",
            ],
            Kind::Point => &[
                "copy_to",
                "doc_values",
                "fields",
                "ignore_malformed",
                "ignore_z_value",
                "index",
                "meta",
                "null_value",
                "store",
                "synthetic_source_keep",
            ],
            Kind::GeoShape => &[
                "coerce",
                "copy_to",
                "doc_values",
                "fields",
                "ignore_malformed",
                "ignore_z_value",
                "index",
                "meta",
                "on_script_error",
                "orientation",
                "script",
                "store",
                "synthetic_source_keep",
            ],
            Kind::Shape => &[
                "coerce",
                "copy_to",
                "doc_values",
                "fields",
                "ignore_malformed",
                "ignore_z_value",
                "index",
                "meta",
                "orientation",
                "synthetic_source_keep",
            ],
            kind if kind.is_numeric() => NUMBER,
            kind if kind.ends().is_some() => RANGE,
            // What the others take is up to those who implement them.
            _ => &[],
        }
    }

    /// Whether an option may be given as `null`.
    pub(crate) fn takes_null(self, option: &str) -> bool {
        option == "null_value"
            || (self == Kind::DenseVector && matches!(option, "similarity" | "index_options"))
            || (self == Kind::SparseVector && option == "index_options")
    }

    /// Whether fields of this type have such an option.
    pub fn takes(self, option: &str) -> bool {
        self.check_option("", option).is_ok()
    }

    pub(crate) fn check_option(self, field: &str, option: &str) -> Result<()> {
        let is_checked = self.is_object()
            || self.has_features()
            || matches!(self, Kind::Alias | Kind::Completion | Kind::ConstantKeyword | Kind::DenseVector);
        if self.field_type().is_none() && !is_checked {
            return Ok(());
        }
        if option == "boost" && (self.has_features() || self == Kind::Completion) {
            return Err(mapping_error(format!("Unknown parameter [boost] on mapper [{field}]")));
        }
        let is_known = match option {
            "scaling_factor" => self == Kind::ScaledFloat,
            "index_terms" => !matches!(self, Kind::ScaledFloat | Kind::UnsignedLong),
            "time_series_dimension" => self != Kind::ScaledFloat,
            _ => true,
        };
        if is_known && self.options().contains(&option) {
            return Ok(());
        }
        Err(mapping_error(format!(
            "unknown parameter [{option}] on mapper [{field}] of type [{}]",
            self.name()
        )))
    }
}

impl From<FieldType> for Kind {
    /// The type that is held like this and nothing more.
    fn from(field_type: FieldType) -> Self {
        match field_type {
            FieldType::Text => Kind::Text,
            FieldType::Keyword => Kind::Keyword,
            FieldType::Long => Kind::Long,
            FieldType::UnsignedLong => Kind::UnsignedLong,
            FieldType::Double => Kind::Double,
            FieldType::Boolean => Kind::Boolean,
            FieldType::Date => Kind::Date,
            FieldType::Ip => Kind::Ip,
            FieldType::Binary => Kind::Binary,
            FieldType::Range => Kind::LongRange,
            FieldType::Point => Kind::GeoPoint,
            FieldType::Place => Kind::Point,
            FieldType::Shape => Kind::GeoShape,
        }
    }
}

/// A mapping that makes no sense.
pub fn mapping_error(reason: impl Into<String>) -> Error {
    Problem::bad("mapper_parsing_exception", reason).into()
}
