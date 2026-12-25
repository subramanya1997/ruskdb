//! Making one list of documents out of several.
//!
//! Each list gives a document a share, by where it stands in the list or by
//! the score it has there, and the shares are added up. A list that does not
//! have a document gives it nothing.

/// What the share of a document goes by.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Merge {
    /// Its rank: one divided by the sum of `constant` and the rank, where the
    /// first has rank 1. Known as reciprocal rank fusion.
    Ranks { constant: u32 },
    /// Its score, once that has been normalized.
    Scores,
}

/// How the scores of a list are made comparable to those of another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Normalizer {
    /// Not at all.
    #[default]
    None,
    /// From 0 for the least to 1 for the greatest.
    MinMax,
    /// As a vector of length 1.
    L2,
}

impl Normalizer {
    pub const NAMES: [(&str, Self); 3] =
        [("none", Self::None), ("minmax", Self::MinMax), ("l2_norm", Self::L2)];

    pub fn named(name: &str) -> Option<Self> {
        Self::NAMES.iter().find(|(known, _)| *known == name).map(|(_, normalizer)| *normalizer)
    }

    fn apply(self, scores: &mut [f32]) {
        match self {
            Normalizer::None => {}
            Normalizer::MinMax => {
                let least = scores.iter().copied().fold(f32::INFINITY, f32::min);
                let greatest = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                let range = greatest - least;
                for score in scores {
                    // If all are the same, all are the best.
                    *score = if range > 0.0 { (*score - least) / range } else { 1.0 };
                }
            }
            Normalizer::L2 => {
                let squares: f64 = scores.iter().map(|score| f64::from(*score).powi(2)).sum();
                let length = squares.sqrt();
                if length > 0.0 {
                    scores.iter_mut().for_each(|score| *score = (f64::from(*score) / length) as f32);
                }
            }
        }
    }
}

impl Merge {
    /// The share that each document of a list gets, given their scores with
    /// the best document first.
    pub fn shares(self, mut scores: Vec<f32>, normalizer: Normalizer, weight: f32) -> Vec<f32> {
        match self {
            Merge::Ranks { constant } => {
                let places = scores.iter_mut().zip(1..);
                places.for_each(|(share, rank)| *share = 1.0 / (constant as f32 + rank as f32));
            }
            Merge::Scores => normalizer.apply(&mut scores),
        }
        // Documents may have been put first with scores that are not far from
        // the greatest there are.
        scores.iter_mut().for_each(|share| *share = (*share * weight).clamp(f32::MIN, f32::MAX));
        scores
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_count_whatever_the_scores() {
        let merge = Merge::Ranks { constant: 1 };
        let shares = |scores: &[f32], weight| merge.shares(scores.to_vec(), Normalizer::MinMax, weight);
        assert_eq!(shares(&[9.0, 9.0, 0.5], 1.0), [1.0 / 2.0, 1.0 / 3.0, 1.0 / 4.0]);
        assert_eq!(shares(&[0.1, 7.0], 3.0), [1.5, 1.0]);
        assert!(shares(&[], 1.0).is_empty());
        let merge = Merge::Ranks { constant: 60 };
        assert_eq!(merge.shares(vec![1.0], Normalizer::None, 1.0), [0.016393442]);
    }

    #[test]
    fn scores_are_normalized_and_weighed() {
        let shares =
            |scores: &[f32], normalizer, weight| Merge::Scores.shares(scores.to_vec(), normalizer, weight);
        assert_eq!(shares(&[4.0, 3.0, 2.0], Normalizer::MinMax, 2.0), [2.0, 1.0, 0.0]);
        assert_eq!(shares(&[4.0, 3.0, 2.0], Normalizer::None, 0.5), [2.0, 1.5, 1.0]);
        assert_eq!(shares(&[4.0, 3.0], Normalizer::L2, 1.0), [0.8, 0.6]);
        // There is nothing to tell them apart by.
        assert_eq!(shares(&[7.0], Normalizer::MinMax, 1.5), [1.5]);
        assert_eq!(shares(&[7.0, 7.0], Normalizer::MinMax, 1.0), [1.0, 1.0]);
        assert_eq!(shares(&[0.0, 0.0], Normalizer::L2, 1.0), [0.0, 0.0]);
        assert_eq!(shares(&[-1.0, -3.0], Normalizer::MinMax, 1.0), [1.0, 0.0]);
        // As great as scores can be.
        assert_eq!(shares(&[3e38, 1.0], Normalizer::L2, 1.0)[0], 1.0);
    }
}
