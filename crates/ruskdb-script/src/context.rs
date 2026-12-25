//! What scripts are for. The use decides which variables and functions a
//! script has, and what becomes of its result.

use std::rc::Rc;

use crate::types::{self, ClassId, Ty, ty};
use crate::value::Value;

/// The contexts of Elasticsearch, by its names for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Context {
    Score,
    Filter,
    /// Script fields.
    Field,
    NumberSort,
    StringSort,
    BytesRefSort,
    /// Values for aggregations, with `_value`.
    Aggs,
    AggsInit,
    AggsMap,
    AggsCombine,
    AggsReduce,
    BucketAggregation,
    /// `bucket_selector`.
    AggregationSelector,
    MovingFunction,
    ScriptHeuristic,
    TermsSet,
    Update,
    UpdateByQuery,
    Reindex,
    Ingest,
    /// The `if` of an ingest processor.
    ProcessorConditional,
    // Runtime fields, by the type of the field.
    BooleanField,
    DateField,
    DoubleField,
    LongField,
    KeywordField,
    IpField,
    GeoPointField,
    GeometryField,
    CompositeField,
    Similarity,
    SimilarityWeight,
    /// `predicate_token_filter` and the like.
    Analysis,
    /// `script` of an intervals query.
    Interval,
    WatcherCondition,
    WatcherTransform,
    PainlessTest,
}

/// Variables a context provides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Global {
    Params,
    Doc,
    /// `params._fields`
    Stored,
    Score,
    TermStats,
    /// `_value`
    Value,
    /// `ctx`, and also `state`, `states`, `token`, `interval`: whatever one
    /// thing a context hands to its script.
    Subject,
    /// `values` of a moving function, or `weight` of a similarity.
    Second,
    Query,
    SimilarityField,
    Term,
    SimilarityDoc,
}

pub(crate) struct Variable {
    pub name: &'static str,
    pub global: Global,
    pub ty: Ty,
}

const fn variable(name: &'static str, global: Global, ty: Ty) -> Variable {
    Variable { name, global, ty }
}

const MAP: Ty = ty::class(types::MAP);
const PARAMS: Variable = variable("params", Global::Params, MAP);
const DOC: Variable = variable("doc", Global::Doc, MAP);
const SCORE: Variable = variable("_score", Global::Score, ty::DOUBLE);
const CTX: Variable = variable("ctx", Global::Subject, MAP);
const STATE: Variable = variable("state", Global::Subject, MAP);
const QUERY: Variable = variable("query", Global::Query, ty::class(types::SIMILARITY_QUERY));
const FIELD: Variable = variable("field", Global::SimilarityField, ty::class(types::SIMILARITY_FIELD));
const TERM: Variable = variable("term", Global::Term, ty::class(types::SIMILARITY_TERM));

impl Context {
    pub const ALL: &[Context] = &[
        Context::Score,
        Context::Filter,
        Context::Field,
        Context::NumberSort,
        Context::StringSort,
        Context::BytesRefSort,
        Context::Aggs,
        Context::AggsInit,
        Context::AggsMap,
        Context::AggsCombine,
        Context::AggsReduce,
        Context::BucketAggregation,
        Context::AggregationSelector,
        Context::MovingFunction,
        Context::ScriptHeuristic,
        Context::TermsSet,
        Context::Update,
        Context::UpdateByQuery,
        Context::Reindex,
        Context::Ingest,
        Context::ProcessorConditional,
        Context::BooleanField,
        Context::DateField,
        Context::DoubleField,
        Context::LongField,
        Context::KeywordField,
        Context::IpField,
        Context::GeoPointField,
        Context::GeometryField,
        Context::CompositeField,
        Context::Similarity,
        Context::SimilarityWeight,
        Context::Analysis,
        Context::Interval,
        Context::WatcherCondition,
        Context::WatcherTransform,
        Context::PainlessTest,
    ];

    /// The name used by stored scripts and `_scripts/painless/_execute`.
    pub fn name(self) -> &'static str {
        match self {
            Context::Score => "score",
            Context::Filter => "filter",
            Context::Field => "field",
            Context::NumberSort => "number_sort",
            Context::StringSort => "string_sort",
            Context::BytesRefSort => "bytesref_sort",
            Context::Aggs => "aggs",
            Context::AggsInit => "aggs_init",
            Context::AggsMap => "aggs_map",
            Context::AggsCombine => "aggs_combine",
            Context::AggsReduce => "aggs_reduce",
            Context::BucketAggregation => "bucket_aggregation",
            Context::AggregationSelector => "aggregation_selector",
            Context::MovingFunction => "moving-function",
            Context::ScriptHeuristic => "script_heuristic",
            Context::TermsSet => "terms_set",
            Context::Update => "update",
            Context::UpdateByQuery => "update_by_query",
            Context::Reindex => "reindex",
            Context::Ingest => "ingest",
            Context::ProcessorConditional => "processor_conditional",
            Context::BooleanField => "boolean_field",
            Context::DateField => "date_field",
            Context::DoubleField => "double_field",
            Context::LongField => "long_field",
            Context::KeywordField => "keyword_field",
            Context::IpField => "ip_field",
            Context::GeoPointField => "geo_point_field",
            Context::GeometryField => "geometry_field",
            Context::CompositeField => "composite_field",
            Context::Similarity => "similarity",
            Context::SimilarityWeight => "similarity_weight",
            Context::Analysis => "analysis",
            Context::Interval => "interval",
            Context::WatcherCondition => "watcher_condition",
            Context::WatcherTransform => "watcher_transform",
            Context::PainlessTest => "painless_test",
        }
    }

    pub fn named(name: &str) -> Option<Context> {
        Self::ALL.iter().copied().find(|c| c.name() == name)
    }

    /// What the script as a whole returns.
    /// How many values are handed to a script as such, not through methods.
    pub(crate) fn arguments(self) -> usize {
        match self {
            Context::Score | Context::Analysis | Context::Interval | Context::ScriptHeuristic => 1,
            Context::MovingFunction => 2,
            Context::SimilarityWeight => 3,
            Context::Similarity => 5,
            _ => 0,
        }
    }

    pub(crate) fn returns(self) -> Ty {
        use Context::*;
        match self {
            Score | NumberSort | MovingFunction | ScriptHeuristic | Similarity | SimilarityWeight => {
                ty::DOUBLE
            }
            Filter | AggregationSelector | ProcessorConditional | Analysis | Interval | WatcherCondition => {
                ty::BOOL
            }
            StringSort => ty::STRING,
            BucketAggregation | TermsSet => ty::class(types::NUMBER),
            Field | BytesRefSort | Aggs | AggsCombine | AggsReduce | WatcherTransform | PainlessTest => {
                ty::OBJECT
            }
            _ => ty::VOID,
        }
    }

    pub(crate) fn variables(self) -> &'static [Variable] {
        use Context::*;
        match self {
            Score => {
                const {
                    &[
                        PARAMS,
                        DOC,
                        SCORE,
                        variable("_termStats", Global::TermStats, ty::class(types::TERM_STATS)),
                    ]
                }
            }
            NumberSort | StringSort | BytesRefSort => const { &[PARAMS, DOC, SCORE] },
            Aggs => {
                const {
                    &[
                        PARAMS,
                        DOC,
                        variable("_score", Global::Score, ty::class(types::NUMBER)),
                        variable("_value", Global::Value, ty::DEF),
                    ]
                }
            }
            AggsInit | AggsCombine => const { &[PARAMS, STATE] },
            AggsMap => const { &[PARAMS, STATE, DOC, SCORE] },
            AggsReduce => const { &[PARAMS, variable("states", Global::Subject, ty::class(types::LIST))] },
            MovingFunction => {
                const { &[PARAMS, variable("values", Global::Second, Ty { base: types::Base::Double, dims: 1 })] }
            }
            Filter | Field | TermsSet | BooleanField | DateField | DoubleField | LongField | KeywordField
            | IpField | GeoPointField | GeometryField | CompositeField => const { &[PARAMS, DOC] },
            Update | UpdateByQuery | Reindex | Ingest | ProcessorConditional | WatcherCondition
            | WatcherTransform => const { &[PARAMS, CTX] },
            Similarity => {
                const {
                    &[
                        variable("weight", Global::Second, ty::DOUBLE),
                        QUERY,
                        FIELD,
                        TERM,
                        variable("doc", Global::SimilarityDoc, ty::class(types::SIMILARITY_DOC)),
                    ]
                }
            }
            SimilarityWeight => const { &[QUERY, FIELD, TERM] },
            Analysis => const { &[variable("token", Global::Subject, ty::class(types::TOKEN))] },
            Interval => const { &[variable("interval", Global::Subject, ty::class(types::INTERVAL))] },
            BucketAggregation | AggregationSelector | ScriptHeuristic | PainlessTest => const { &[PARAMS] },
        }
    }

    /// What `params` has besides the parameters: ways to the document.
    pub(crate) fn lookups(self) -> &'static [&'static str] {
        use Context::*;
        match self {
            Score | Field | NumberSort | StringSort | BytesRefSort | Aggs | AggsMap | TermsSet => {
                &["doc", "_source", "_fields", "_doc"]
            }
            BooleanField | DateField | DoubleField | LongField | KeywordField | IpField | GeoPointField
            | GeometryField | CompositeField => &["_source", "_fields"],
            _ => &[],
        }
    }

    /// What `metadata()` returns, where there is that.
    pub(crate) fn metadata(self) -> Option<ClassId> {
        match self {
            Context::Update => Some(types::METADATA),
            Context::UpdateByQuery => Some(types::BY_QUERY_METADATA),
            Context::Reindex => Some(types::REINDEX_METADATA),
            Context::Ingest => Some(types::INGEST_METADATA),
            _ => None,
        }
    }

    /// Classes whose static methods the script can call by their bare names.
    pub(crate) fn functions(self) -> &'static [ClassId] {
        use Context::*;
        match self {
            Score | PainlessTest => &[types::SCORE_FUNCTIONS, types::DOC_FUNCTIONS],
            Filter | Field | NumberSort | StringSort | BytesRefSort | Aggs | AggsMap | TermsSet => {
                &[types::DOC_FUNCTIONS]
            }
            Update => &[types::WRITE_FUNCTIONS, types::UPDATE_FUNCTIONS],
            UpdateByQuery => &[types::WRITE_FUNCTIONS, types::BY_QUERY_FUNCTIONS],
            Reindex => &[types::WRITE_FUNCTIONS, types::REINDEX_FUNCTIONS],
            Ingest => &[types::WRITE_FUNCTIONS, types::INGEST_FUNCTIONS],
            ProcessorConditional => &[types::SOURCE_FUNCTIONS],
            BooleanField => &[types::EMIT_BOOLEAN, types::GROK_FUNCTIONS, types::DOC_FUNCTIONS],
            DateField => &[types::EMIT_DATE, types::GROK_FUNCTIONS, types::DOC_FUNCTIONS],
            DoubleField => &[types::EMIT_DOUBLE, types::GROK_FUNCTIONS, types::DOC_FUNCTIONS],
            LongField => &[types::EMIT_LONG, types::GROK_FUNCTIONS, types::DOC_FUNCTIONS],
            KeywordField | IpField => &[types::EMIT_STRING, types::GROK_FUNCTIONS, types::DOC_FUNCTIONS],
            GeometryField => &[types::EMIT_GEOMETRY, types::GROK_FUNCTIONS, types::DOC_FUNCTIONS],
            GeoPointField => &[types::EMIT_POINT, types::GROK_FUNCTIONS, types::DOC_FUNCTIONS],
            CompositeField => &[types::EMIT_COMPOSITE, types::GROK_FUNCTIONS, types::DOC_FUNCTIONS],
            _ => &[],
        }
    }
}

/// The values of a context's variables.
#[derive(Default)]
pub(crate) struct Globals {
    pub score: f64,
    /// Parameters the script names by constants, by number.
    pub constants: Rc<[Value]>,
    pub params: Value,
    pub doc: Value,
    pub stored: Value,
    pub term_stats: Value,
    pub value: Value,
    pub subject: Value,
    pub second: Value,
    pub similarity: [Value; 4],
    /// What `emit` was called with.
    pub emitted: Vec<Value>,
    /// The name of the runtime field, for errors.
    pub field: Box<str>,
}

impl Globals {
    pub fn get(&self, global: Global) -> Value {
        match global {
            Global::Params => self.params.clone(),
            Global::Doc => self.doc.clone(),
            Global::Stored => self.stored.clone(),
            Global::Score => Value::Double(self.score),
            Global::TermStats => self.term_stats.clone(),
            Global::Value => self.value.clone(),
            Global::Subject => self.subject.clone(),
            Global::Second => self.second.clone(),
            Global::Query => self.similarity[0].clone(),
            Global::SimilarityField => self.similarity[1].clone(),
            Global::Term => self.similarity[2].clone(),
            Global::SimilarityDoc => self.similarity[3].clone(),
        }
    }

    pub fn set(&mut self, global: Global, value: Value) {
        match global {
            Global::Params => self.params = value,
            Global::Doc => self.doc = value,
            Global::Stored => self.stored = value,
            Global::Score => self.score = value.to_f64(),
            Global::TermStats => self.term_stats = value,
            Global::Value => self.value = value,
            Global::Subject => self.subject = value,
            Global::Second => self.second = value,
            Global::Query => self.similarity[0] = value,
            Global::SimilarityField => self.similarity[1] = value,
            Global::Term => self.similarity[2] = value,
            Global::SimilarityDoc => self.similarity[3] = value,
        }
    }

    pub fn roots(&self) -> impl Iterator<Item = &Value> {
        [&self.params, &self.doc, &self.term_stats, &self.value, &self.subject, &self.second]
            .into_iter()
            .chain(&self.similarity)
            .chain(self.constants.iter())
    }
}
