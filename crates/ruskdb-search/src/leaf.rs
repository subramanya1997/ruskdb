//! Searching one split. Everything here is synchronous tantivy work and
//! must run on a blocking thread.

use std::cmp::Ordering;

use ruskdb_common::{Error, FieldType, Result};
use tantivy::aggregation::agg_req::Aggregations;
use tantivy::aggregation::intermediate_agg_result::IntermediateAggregationResults;
use tantivy::aggregation::{AggContextParams, AggregationLimitsGuard, DistributedAggregationCollector};
use tantivy::collector::{Count, MultiCollector, TopDocs};
use tantivy::query::Query;
use tantivy::tokenizer::TokenizerManager;
use tantivy::{DateTime, DocAddress, Order, Searcher};

/// A hit's rank key. All keys in one search are the same variant.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SortValue {
    Score(f32),
    Long(Option<i64>),
    Double(Option<f64>),
    /// Microseconds since the epoch.
    Date(Option<i64>),
    Keyword(Option<String>),
}

impl SortValue {
    /// Ascending order with missing values greatest. Callers reverse it for
    /// descending sorts, except that missing values always sort last.
    fn cmp_present(&self, other: &Self) -> Ordering {
        fn opt<T: PartialOrd>(a: &Option<T>, b: &Option<T>) -> Option<Ordering> {
            match (a, b) {
                (Some(a), Some(b)) => a.partial_cmp(b),
                _ => None,
            }
        }
        let ordering = match (self, other) {
            (SortValue::Score(a), SortValue::Score(b)) => a.partial_cmp(b),
            (SortValue::Long(a), SortValue::Long(b)) | (SortValue::Date(a), SortValue::Date(b)) => opt(a, b),
            (SortValue::Double(a), SortValue::Double(b)) => opt(a, b),
            (SortValue::Keyword(a), SortValue::Keyword(b)) => opt(a, b),
            _ => None,
        };
        ordering.unwrap_or(Ordering::Equal)
    }

    fn is_missing(&self) -> bool {
        matches!(
            self,
            SortValue::Long(None)
                | SortValue::Double(None)
                | SortValue::Date(None)
                | SortValue::Keyword(None)
        )
    }

    /// Orders so that the best hit comes first.
    pub(crate) fn rank(&self, other: &Self, descending: bool) -> Ordering {
        match (self.is_missing(), other.is_missing()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                let ordering = self.cmp_present(other);
                if descending { ordering.reverse() } else { ordering }
            }
        }
    }

    pub(crate) fn to_json(&self) -> serde_json::Value {
        match self {
            SortValue::Score(s) => (*s).into(),
            SortValue::Long(v) => (*v).into(),
            SortValue::Double(v) => (*v).into(),
            // Elasticsearch reports date sort values in epoch milliseconds.
            SortValue::Date(v) => v.map(|micros| micros.div_euclid(1000)).into(),
            SortValue::Keyword(v) => v.clone().into(),
        }
    }
}

/// How to rank hits, resolved against the mapping.
#[derive(Debug, Clone)]
pub(crate) enum Ranking {
    Score,
    Field { name: String, field_type: FieldType, descending: bool },
}

impl Ranking {
    pub(crate) fn descending(&self) -> bool {
        match self {
            Ranking::Score => true,
            Ranking::Field { descending, .. } => *descending,
        }
    }
}

pub(crate) struct LeafRequest {
    pub query: Box<dyn Query>,
    /// How many top hits to return; zero skips hit collection.
    pub top_k: usize,
    pub ranking: Ranking,
    pub aggs: Option<Aggregations>,
    pub tokenizers: TokenizerManager,
}

pub(crate) struct LeafResponse {
    pub total: u64,
    pub hits: Vec<(SortValue, DocAddress)>,
    pub aggs: Option<IntermediateAggregationResults>,
}

pub(crate) fn agg_limits() -> AggregationLimitsGuard {
    // 500 MB of aggregation state and Elasticsearch's default bucket cap.
    AggregationLimitsGuard::new(Some(500 << 20), Some(65_535))
}

pub(crate) fn search(searcher: &Searcher, request: &LeafRequest) -> Result<LeafResponse> {
    let err = |e: tantivy::TantivyError| match e {
        tantivy::TantivyError::InvalidArgument(msg) | tantivy::TantivyError::SchemaError(msg) => {
            Error::InvalidRequest(msg)
        }
        tantivy::TantivyError::AggregationError(e) => Error::InvalidRequest(e.to_string()),
        other => Error::Index(other.to_string()),
    };
    let mut collectors = MultiCollector::new();
    let count = collectors.add_collector(Count);
    let aggs = request.aggs.as_ref().map(|aggs| {
        let context = AggContextParams::new(agg_limits(), request.tokenizers.clone());
        collectors.add_collector(DistributedAggregationCollector::from_aggs(aggs.clone(), context))
    });

    // Each ranking yields a differently typed collector, so the handle for
    // extracting its results is typed per branch too.
    enum Top<S, L, D, T, K> {
        None,
        Score(S),
        Long(L),
        Double(D),
        Date(T),
        Keyword(K),
    }
    let top = if request.top_k == 0 {
        Top::None
    } else {
        let docs = TopDocs::with_limit(request.top_k);
        match &request.ranking {
            Ranking::Score => Top::Score(collectors.add_collector(docs.order_by_score())),
            Ranking::Field { name, field_type, descending } => {
                let order = if *descending { Order::Desc } else { Order::Asc };
                match field_type {
                    FieldType::Long => {
                        Top::Long(collectors.add_collector(docs.order_by_fast_field::<i64>(name, order)))
                    }
                    FieldType::Double => {
                        Top::Double(collectors.add_collector(docs.order_by_fast_field::<f64>(name, order)))
                    }
                    FieldType::Date => {
                        Top::Date(collectors.add_collector(docs.order_by_fast_field::<DateTime>(name, order)))
                    }
                    FieldType::Keyword => {
                        Top::Keyword(collectors.add_collector(docs.order_by_string_fast_field(name, order)))
                    }
                    FieldType::Boolean | FieldType::Text => {
                        return Err(Error::InvalidRequest(format!(
                            "cannot sort on field [{name}] of type {field_type:?}"
                        )));
                    }
                }
            }
        }
    };

    let mut fruits = searcher.search(&*request.query, &collectors).map_err(err)?;
    let total = count.extract(&mut fruits) as u64;
    let aggs = aggs.map(|handle| handle.extract(&mut fruits));
    let hits = match top {
        Top::None => Vec::new(),
        Top::Score(h) => h.extract(&mut fruits).into_iter().map(|(s, d)| (SortValue::Score(s), d)).collect(),
        Top::Long(h) => h.extract(&mut fruits).into_iter().map(|(v, d)| (SortValue::Long(v), d)).collect(),
        Top::Double(h) => {
            h.extract(&mut fruits).into_iter().map(|(v, d)| (SortValue::Double(v), d)).collect()
        }
        Top::Date(h) => h
            .extract(&mut fruits)
            .into_iter()
            .map(|(v, d)| (SortValue::Date(v.map(DateTime::into_timestamp_micros)), d))
            .collect(),
        Top::Keyword(h) => {
            h.extract(&mut fruits).into_iter().map(|(v, d)| (SortValue::Keyword(v), d)).collect()
        }
    };
    Ok(LeafResponse { total, hits, aggs })
}
