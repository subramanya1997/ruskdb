//! Choosing documents that are not all alike.

use ruskdb_vector::product_score;

/// Vectors of the same length, one after the other.
#[derive(Debug, Default)]
pub(crate) struct Vectors {
    pub dims: usize,
    pub numbers: Vec<f32>,
}

impl Vectors {
    pub fn len(&self) -> usize {
        self.numbers.len() / self.dims.max(1)
    }

    pub fn get(&self, at: usize) -> &[f32] {
        &self.numbers[at * self.dims..(at + 1) * self.dims]
    }
}

/// Chooses as many of the vectors as are wanted, and tells which, in order.
///
/// They come in the order of how good they are. The first to be chosen is the
/// one nearest to `query`, or the first of all if there is none. After that it
/// is always the one with the most left of `lambda` parts of how near it is to
/// the query, once `1 - lambda` parts of how near it is to one already chosen
/// have been taken away. This is known as maximal marginal relevance.
///
/// `go_on` is asked before each comparison; what has been chosen by the time
/// it says no is all there is.
pub(crate) fn choose(
    vectors: &Vectors,
    query: Option<&[f32]>,
    lambda: f32,
    wanted: usize,
    mut go_on: impl FnMut() -> bool,
) -> Vec<usize> {
    let mut near_query = vec![0.0; vectors.len()];
    if let Some(query) = query {
        for (at, near) in near_query.iter_mut().enumerate() {
            if !go_on() {
                return Vec::new();
            }
            *near = product_score(query, vectors.get(at));
        }
    }
    let mut left: Vec<usize> = (0..vectors.len()).collect();
    let mut near_chosen = vec![f32::NEG_INFINITY; vectors.len()];
    let mut chosen: Vec<usize> = Vec::new();
    while chosen.len() < wanted && !left.is_empty() {
        let mut best = (0, f32::NEG_INFINITY);
        for (place, &at) in left.iter().enumerate() {
            let worth = match chosen.last() {
                None => near_query[at],
                Some(&last) => {
                    if !go_on() {
                        return chosen;
                    }
                    let near = product_score(vectors.get(last), vectors.get(at));
                    near_chosen[at] = near_chosen[at].max(near);
                    lambda * near_query[at] - (1.0 - lambda) * near_chosen[at]
                }
            };
            if worth > best.1 {
                best = (place, worth);
            }
        }
        chosen.push(left.remove(best.0));
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vectors(each: &[[f32; 2]]) -> Vectors {
        Vectors { dims: 2, numbers: each.concat() }
    }

    #[test]
    fn what_is_like_something_chosen_comes_later() {
        // Two groups, the first of which is ahead.
        let all = vectors(&[[1.0, 0.0], [0.9, 0.1], [0.95, 0.0], [0.0, 1.0], [0.1, 0.8]]);
        assert_eq!(choose(&all, None, 0.5, 2, || true), [0, 3]);
        // The nearest is the first, whatever else counts.
        assert_eq!(choose(&all, Some(&[0.0, 1.0]), 0.0, 2, || true), [3, 0]);
        // Only being near counts.
        assert_eq!(choose(&all, Some(&[1.0, 0.0]), 1.0, 3, || true), [0, 2, 1]);
        assert_eq!(choose(&all, None, 0.5, 9, || true).len(), 5);
        assert_eq!(choose(&all, None, 0.5, 0, || true), [0; 0]);
        assert_eq!(choose(&Vectors::default(), None, 0.5, 3, || true), [0; 0]);
    }

    #[test]
    fn it_ends_when_it_is_told_to() {
        let all = vectors(&[[1.0, 0.0]; 10]);
        let mut left = 12;
        let go_on = || {
            left -= 1;
            left > 0
        };
        assert_eq!(choose(&all, None, 0.5, 10, go_on), [0, 1]);
    }
}
