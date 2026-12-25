//! How similar two vectors are, as the score of a document.

use crate::{Element, Numbers, Similarity, Space, bfloats, floats, kernel};

/// Compares stored vectors with one that somebody asks about.
#[derive(Debug)]
pub struct Scorer {
    /// What the vectors are like, with the similarity asked for.
    space: Space,
    query: Query,
    stored: Stored,
}

/// How to come from what is stored to what is compared.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Stored {
    /// It is stored for this similarity.
    Fit,
    /// How long a vector is has to be worked out.
    Unmeasured,
    /// The vectors have a length of 1, and that is not what is asked about.
    Shortened,
}

#[derive(Debug)]
enum Query {
    /// With a length of 1 where only the angle counts.
    Floats(Vec<f32>),
    Bytes {
        numbers: Vec<i8>,
        squares: i32,
    },
}

impl Scorer {
    pub(crate) fn new(own: Space, similarity: Similarity, query: &Numbers) -> Result<Self, String> {
        let mut space = Space { similarity, ..own };
        let stored = if own.keeps_units() && !space.keeps_units() {
            Stored::Shortened
        } else if space.element.is_float() && similarity == Similarity::Cosine && own.similarity != similarity
        {
            Stored::Unmeasured
        } else {
            Stored::Fit
        };
        let magnitude = space.check(query)?;
        let query = match query {
            Numbers::Floats(floats) if space.similarity == Similarity::Cosine => {
                Query::Floats(floats.iter().map(|n| n / magnitude).collect())
            }
            Numbers::Floats(floats) => Query::Floats(floats.clone()),
            Numbers::Bytes(bytes) => Query::Bytes {
                numbers: bytes.clone(),
                squares: bytes.iter().map(|n| i32::from(*n) * i32::from(*n)).sum(),
            },
        };
        if stored == Stored::Shortened {
            space.element = Element::Float;
        }
        Ok(Self { space, query, stored })
    }

    /// The score of a stored vector; `magnitude` is what was kept along with
    /// it, if [`Space::keeps_magnitudes`].
    #[inline]
    pub fn score(&self, stored: &[u8], magnitude: f32) -> f32 {
        match self.stored {
            Stored::Fit => self.compare(stored, magnitude),
            Stored::Unmeasured => {
                let squares: f32 = match self.space.element {
                    Element::Bfloat16 => bfloats(stored).map(|n| n * n).sum(),
                    _ => floats(stored).map(|n| n * n).sum(),
                };
                // A vector without a length points nowhere.
                if squares == 0.0 { 0.0 } else { self.compare(stored, squares.sqrt()) }
            }
            Stored::Shortened => {
                let whole: Vec<u8> = bfloats(stored).flat_map(|n| (n * magnitude).to_le_bytes()).collect();
                self.compare(&whole, 1.0)
            }
        }
    }

    #[inline]
    fn compare(&self, stored: &[u8], magnitude: f32) -> f32 {
        let Space { element, similarity, dims } = self.space;
        match &self.query {
            Query::Floats(query) => {
                let wide = element == Element::Float;
                if similarity == Similarity::L2Norm {
                    return of_distance(if wide {
                        kernel::distance_floats(query, stored)
                    } else {
                        kernel::distance_bfloats(query, stored)
                    });
                }
                let product =
                    if wide { kernel::dot_floats(query, stored) } else { kernel::dot_bfloats(query, stored) };
                match similarity {
                    Similarity::MaxInnerProduct => of_product(product),
                    Similarity::Cosine if wide || self.stored == Stored::Unmeasured => {
                        of_cosine(product / magnitude)
                    }
                    _ => of_cosine(product),
                }
            }
            Query::Bytes { numbers, .. } if element == Element::Bit => {
                (dims as f32 - kernel::hamming(numbers, stored) as f32) / dims as f32
            }
            Query::Bytes { numbers, squares } => match similarity {
                Similarity::L2Norm => of_distance(kernel::distance_bytes(numbers, stored) as f32),
                Similarity::DotProduct => of_byte_product(kernel::dot_bytes(numbers, stored) as f32, dims),
                Similarity::MaxInnerProduct => of_product(kernel::dot_bytes(numbers, stored) as f32),
                Similarity::Cosine => {
                    let product = f64::from(kernel::dot_bytes(numbers, stored));
                    let own = f64::from(own_squares(stored));
                    of_cosine((product / (f64::from(*squares) * own).sqrt()) as f32)
                }
            },
        }
    }
}

fn own_squares(stored: &[u8]) -> i32 {
    stored.iter().map(|b| i32::from(i16::from(*b as i8) * i16::from(*b as i8))).sum()
}

pub(crate) fn of_distance(square: f32) -> f32 {
    1.0 / (1.0 + square)
}

/// Of the product of vectors with a length of 1, whose last digits may make
/// it larger than it can be.
fn of_cosine(product: f32) -> f32 {
    (1.0 + product.clamp(-1.0, 1.0)) / 2.0
}

pub(crate) fn of_byte_product(product: f32, dims: usize) -> f32 {
    0.5 + product / (dims as f32 * 32768.0)
}

/// How similar two vectors of the same length are by their product, as
/// [`Similarity::MaxInnerProduct`] has it.
pub fn product_score(a: &[f32], b: &[f32]) -> f32 {
    of_product(kernel::dot(a, b))
}

/// Scores have to be positive, and to grow with the product.
pub(crate) fn of_product(product: f32) -> f32 {
    if product < 0.0 { 1.0 / (1.0 - product) } else { product + 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scores Elasticsearch 9.6 gives.
    #[test]
    fn scores_are_those_of_elasticsearch() {
        use Element::*;
        use Similarity::*;
        let (doc, query) = (vec![1.5, -2.25, 3.1, 0.4], vec![0.1, 0.7, -0.2, 2.5]);
        let away: Vec<f32> = query.iter().map(|n: &f32| -n).collect();
        let (unit, other) = (vec![0.5, 0.5, -0.5, 0.5], vec![0.5, -0.5, 0.5, 0.5]);
        let floats = |a: &Vec<f32>, b: &Vec<f32>| (Numbers::Floats(a.clone()), Numbers::Floats(b.clone()));
        let bytes = || (Numbers::Bytes(vec![12, -7, 100, -128]), Numbers::Bytes(vec![-3, 4, 55, 127]));
        for (element, similarity, (doc, query), wanted) in [
            (Float, L2Norm, floats(&doc, &query), 0.03708855),
            (Float, Cosine, floats(&doc, &query), 0.45148504),
            (Float, Cosine, floats(&doc, &away), 0.54851496),
            (Float, MaxInnerProduct, floats(&doc, &query), 0.48899755),
            (Float, MaxInnerProduct, floats(&doc, &away), 2.045),
            (Float, DotProduct, floats(&unit, &other), 0.5),
            (Bfloat16, L2Norm, floats(&doc, &query), 0.037147585),
            (Bfloat16, Cosine, floats(&doc, &query), 0.4516359),
            (Bfloat16, Cosine, floats(&vec![0.1, 0.2, 0.3], &vec![0.3, 0.1, -0.7]), 0.22220436),
            (Byte, L2Norm, bytes(), 1.4837456e-05),
            (Byte, Cosine, bytes(), 0.26037544),
            (Byte, MaxInnerProduct, bytes(), 9.24129e-05),
            (Byte, DotProduct, bytes(), 0.41744995),
        ] {
            let dims = match &doc {
                Numbers::Floats(floats) => floats.len(),
                Numbers::Bytes(bytes) => bytes.len(),
            };
            let space = Space { element, similarity, dims };
            let stored = space.encode(&doc).unwrap();
            let score = space.scorer(&query).unwrap().score(&stored.bytes, stored.magnitude);
            assert!((score - wanted).abs() <= wanted * 2e-7, "{space:?}: {score} instead of {wanted}");
        }
        let space = Space { element: Bit, similarity: L2Norm, dims: 8 };
        assert_eq!(space.scorer(&Numbers::Bytes(vec![5])).unwrap().score(&[2], 0.0), 0.625);
    }

    /// Whatever similarity vectors are stored for, they can be compared by
    /// any other.
    #[test]
    fn similarities_other_than_the_own() {
        let query = Numbers::Floats(vec![0.5, -1.0, 0.25]);
        let doc = Numbers::Floats(vec![1.5, 2.0, -3.0]);
        for element in [Element::Float, Element::Bfloat16] {
            let score = |own: Similarity, asked: Similarity| {
                let space = Space { element, similarity: own, dims: 3 };
                let stored = space.encode(&doc).unwrap();
                space.scorer_by(asked, &query).unwrap().score(&stored.bytes, stored.magnitude)
            };
            for asked in [Similarity::L2Norm, Similarity::Cosine, Similarity::MaxInnerProduct] {
                for own in [Similarity::L2Norm, Similarity::Cosine, Similarity::MaxInnerProduct] {
                    let (got, wanted) = (score(own, asked), score(asked, asked));
                    assert!((got - wanted).abs() < wanted * 0.01, "{element:?} {own:?} {asked:?}");
                }
            }
        }
        let space = Space { element: Element::Float, similarity: Similarity::L2Norm, dims: 3 };
        assert_eq!(space.scorer_by(Similarity::Cosine, &query).unwrap().score(&[0; 12], 1.0), 0.0);
    }

    /// A threshold lets through exactly what is similar enough.
    #[test]
    fn thresholds_are_scores() {
        use Similarity::*;
        for (similarity, threshold, just_enough, too_little) in [
            (L2Norm, 5.0, [3.0, 4.0], [3.1, 4.0]),
            (MaxInnerProduct, 6.0, [3.0, 3.0], [2.9, 3.0]),
            (MaxInnerProduct, -6.0, [-3.0, -3.0], [-3.1, -3.0]),
        ] {
            let space = Space { element: Element::Float, similarity, dims: 2 };
            let query = if similarity == L2Norm { vec![0.0, 0.0] } else { vec![1.0, 1.0] };
            let scorer = space.scorer(&Numbers::Floats(query)).unwrap();
            let score = |numbers: [f32; 2]| {
                let stored = space.encode(&Numbers::Floats(numbers.to_vec())).unwrap();
                scorer.score(&stored.bytes, stored.magnitude)
            };
            assert!(score(just_enough) >= space.least_score(threshold));
            assert!(score(too_little) < space.least_score(threshold));
        }
    }
}
