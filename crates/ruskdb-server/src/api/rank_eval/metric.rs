//! How good a ranking is, by what people think of the documents in it.

use ruskdb_common::{Error, Result, java_text};
use serde_json::{Value, json};

use super::{by_name, malformed, missing};

/// A way to measure a ranking, and how much of it to look at.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Metric {
    /// As many hits as this are looked at.
    pub k: usize,
    kind: Kind,
}

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    /// How many of the hits are relevant, which takes a rating of at least
    /// `from`.
    Precision { from: i32, ignore_unrated: bool },
    /// How many of the relevant documents are among the hits.
    Recall { from: i32 },
    /// How far up the first relevant hit is.
    ReciprocalRank { from: i32 },
    /// The sum of what the hits are worth, which is less further down. It is
    /// compared to that of the best possible ranking if `normalized`.
    Gain { normalized: bool, unrated: Option<i32> },
    /// How far down someone gets who stops once content.
    Expected { best: i32, unrated: Option<i32> },
}

fn whole(name: &str, value: &Value) -> Result<i32> {
    java_text(value)
        .parse()
        .map_err(|_| malformed(name, Error::invalid(format!("[{name}] is not a whole number"))))
}

fn not_negative(name: &str, value: &Value) -> Result<i32> {
    match whole(name, value)? {
        ..0 => Err(malformed(name, Error::invalid(format!("[{name}] must not be negative")))),
        number => Ok(number),
    }
}

impl Metric {
    /// Reads `{"precision": {"k": 5}}`.
    pub(super) fn from_json(value: &Value) -> Result<Self> {
        let metric = value.as_object().filter(|metric| metric.len() == 1);
        let Some((name, options)) = metric.and_then(|metric| metric.iter().next()) else {
            return Err(Error::invalid("[metric] must be an object that names one metric"));
        };
        let mut metric = Self {
            k: 10,
            kind: match name.as_str() {
                "precision" => Kind::Precision { from: 1, ignore_unrated: false },
                "recall" => Kind::Recall { from: 1 },
                "mean_reciprocal_rank" => Kind::ReciprocalRank { from: 1 },
                "dcg" => Kind::Gain { normalized: false, unrated: None },
                "expected_reciprocal_rank" => Kind::Expected { best: -1, unrated: None },
                other => return Err(by_name("named_object_not_found_exception", other, None)),
            },
        };
        let options =
            options.as_object().ok_or_else(|| Error::invalid(format!("[{name}] must be an object")))?;
        for (option, value) in options {
            match (option.as_str(), &mut metric.kind) {
                ("k", _) => metric.k = not_negative(option, value)? as usize,
                (
                    "relevant_rating_threshold",
                    Kind::Precision { from, .. } | Kind::Recall { from } | Kind::ReciprocalRank { from },
                ) => *from = not_negative(option, value)?,
                ("ignore_unlabeled", Kind::Precision { ignore_unrated: flag, .. })
                | ("normalize", Kind::Gain { normalized: flag, .. }) => {
                    *flag = value
                        .as_bool()
                        .ok_or_else(|| Error::invalid(format!("[{option}] must be a boolean")))?;
                }
                ("unknown_doc_rating", Kind::Gain { unrated, .. } | Kind::Expected { unrated, .. }) => {
                    *unrated = (!value.is_null()).then(|| whole(option, value)).transpose()?;
                }
                ("maximum_relevance", Kind::Expected { best, .. }) => *best = not_negative(option, value)?,
                (other, _) => return Err(by_name("x_content_parse_exception", other, Some(name))),
            }
        }
        match metric.kind {
            Kind::Expected { best: -1, .. } => Err(missing("maximum_relevance")),
            _ => Ok(metric),
        }
    }

    /// The score of a ranking and how it comes about. `hits` has the ratings
    /// of the hits in order, `all` those of every document that has one.
    pub(super) fn score(&self, hits: &[Option<i32>], all: &[i32]) -> (f64, Value) {
        let share = |part: usize, of: usize| if of == 0 { 0.0 } else { part as f64 / of as f64 };
        let unrated_docs = hits.iter().filter(|rating| rating.is_none()).count();
        let relevant = |from: i32| hits.iter().flatten().filter(|rating| **rating >= from).count();
        match self.kind {
            Kind::Precision { from, ignore_unrated } => {
                let retrieved = hits.len() - if ignore_unrated { unrated_docs } else { 0 };
                let good = relevant(from);
                let details = json!({ "relevant_docs_retrieved": good, "docs_retrieved": retrieved });
                (share(good, retrieved), json!({ "precision": details }))
            }
            Kind::Recall { from } => {
                let (good, there) = (relevant(from), all.iter().filter(|rating| **rating >= from).count());
                let details = json!({ "relevant_docs_retrieved": good, "relevant_docs": there });
                (share(good, there), json!({ "recall": details }))
            }
            Kind::ReciprocalRank { from } => {
                let first = hits.iter().position(|rating| rating.is_some_and(|rating| rating >= from));
                let details = json!({ "first_relevant": first.map_or(-1, |first| first as i64 + 1) });
                (first.map_or(0.0, |first| share(1, first + 1)), json!({ "mean_reciprocal_rank": details }))
            }
            Kind::Gain { normalized, unrated } => {
                let gain = gain(hits.iter().map(|rating| rating.or(unrated)));
                let mut details = json!({ "dcg": gain, "unrated_docs": unrated_docs });
                let mut score = gain;
                if normalized {
                    let mut best = all.to_vec();
                    best.sort_unstable_by(|a, b| b.cmp(a));
                    let ideal = self::gain(best.into_iter().take(self.k).map(Some));
                    score = if ideal == 0.0 { 0.0 } else { gain / ideal };
                    if ideal != 0.0 {
                        details["ideal_dcg"] = json!(ideal);
                        details["normalized_dcg"] = json!(score);
                    }
                }
                (score, json!({ "dcg": details }))
            }
            Kind::Expected { best, unrated } => {
                let (mut score, mut goes_on) = (0.0, 1.0);
                for (at, rating) in hits.iter().enumerate() {
                    let Some(rating) = rating.or(unrated) else { continue };
                    let content = worth(rating) / f64::from(best).exp2();
                    score += goes_on * content / (at + 1) as f64;
                    goes_on *= 1.0 - content;
                }
                (score, json!({ "expected_reciprocal_rank": { "unrated_docs": unrated_docs } }))
            }
        }
    }
}

fn worth(rating: i32) -> f64 {
    f64::from(rating).exp2() - 1.0
}

/// The gain of a ranking, discounted by position.
fn gain(ratings: impl Iterator<Item = Option<i32>>) -> f64 {
    let gain =
        |(at, rating): (usize, Option<i32>)| rating.map(|rating| worth(rating) / ((at + 2) as f64).log2());
    ratings.enumerate().filter_map(gain).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Elasticsearch answers for three hits, of which the second has no
    /// rating.
    #[test]
    fn rankings_are_measured_as_elasticsearch_does() {
        let hits = [Some(1), None, Some(3)];
        let all = [1, 3];
        for (metric, wanted) in [
            (json!({ "precision": {} }), 2.0 / 3.0),
            (json!({ "precision": { "relevant_rating_threshold": 2, "ignore_unlabeled": true } }), 0.5),
            (json!({ "recall": {} }), 1.0),
            (json!({ "mean_reciprocal_rank": { "relevant_rating_threshold": 3 } }), 1.0 / 3.0),
            (json!({ "dcg": {} }), 4.5),
            (json!({ "dcg": { "normalize": true } }), 0.5897053367440438),
            (json!({ "dcg": { "normalize": true, "k": 1 } }), 4.5 / 7.0),
            (json!({ "dcg": { "unknown_doc_rating": 2 } }), 6.392789260714372),
            (json!({ "expected_reciprocal_rank": { "maximum_relevance": 3 } }), 0.3802083333333333),
        ] {
            let (score, _) = Metric::from_json(&metric).unwrap().score(&hits, &all);
            assert!((score - wanted).abs() < 1e-12, "{metric} gives {score}, not {wanted}");
            let nothing = Metric::from_json(&metric).unwrap().score(&[], &[]);
            assert_eq!(nothing.0, 0.0, "{metric}");
        }
        let (_, details) =
            Metric::from_json(&json!({ "mean_reciprocal_rank": {} })).unwrap().score(&[None], &all);
        assert_eq!(details, json!({ "mean_reciprocal_rank": { "first_relevant": -1 } }));
        for wrong in [
            json!({}),
            json!({ "dcg": {}, "recall": {} }),
            json!({ "expected_reciprocal_rank": {} }),
            json!({ "dcg": { "relevant_rating_threshold": 1 } }),
            json!({ "recall": { "k": -1 } }),
        ] {
            assert!(Metric::from_json(&wrong).is_err(), "{wrong}");
        }
    }
}
