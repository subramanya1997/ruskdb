//! Completions and spelling corrections from an index's vocabulary.
//!
//! The vocabulary of a field is every distinct term with its document count,
//! read once from the term dictionaries and kept in memory, sorted. Both
//! features are then pure in-memory work: completion is a binary search and
//! a short scan, correction an edit-distance pass over terms of similar
//! length.

use serde::Serialize;

/// Terms of one field, sorted by term, with document counts.
pub type Vocabulary = Vec<(String, u64)>;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Completion {
    pub text: String,
    pub doc_count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Correction {
    /// The input with misspelt words replaced.
    pub text: String,
    /// `(original, replacement)` for each word that changed.
    pub changes: Vec<(String, String)>,
}

/// Most entries examined for one completion, so a one-letter prefix over a
/// huge vocabulary stays bounded.
const MAX_SCAN: usize = 200_000;

/// The most frequent terms starting with `prefix`.
pub fn complete(vocabulary: &Vocabulary, prefix: &str, size: usize) -> Vec<Completion> {
    let start = vocabulary.partition_point(|(term, _)| term.as_str() < prefix);
    let mut matches: Vec<&(String, u64)> =
        vocabulary[start..].iter().take(MAX_SCAN).take_while(|(term, _)| term.starts_with(prefix)).collect();
    // Most documents first; shorter and alphabetical break ties.
    matches.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.len().cmp(&b.0.len())).then(a.0.cmp(&b.0)));
    matches.into_iter().take(size).map(|(text, n)| Completion { text: text.clone(), doc_count: *n }).collect()
}

/// Edit distance with adjacent transpositions counted as one edit, or `None`
/// once it is certain to exceed `max`.
pub fn edit_distance(a: &str, b: &str, max: usize) -> Option<usize> {
    let a: Vec<char> = a.chars().collect();
    Distance::default().between(&a, b, max)
}

/// Reusable buffers for computing many distances from one word.
#[derive(Default)]
struct Distance {
    other: Vec<char>,
    rows: [Vec<usize>; 3],
}

impl Distance {
    fn between(&mut self, a: &[char], b: &str, max: usize) -> Option<usize> {
        self.other.clear();
        self.other.extend(b.chars());
        let b = &self.other;
        if a.len().abs_diff(b.len()) > max {
            return None;
        }
        let [before, previous, current] = &mut self.rows;
        for row in [&mut *before, &mut *previous, &mut *current] {
            row.clear();
            row.resize(b.len() + 1, 0);
        }
        for (j, cell) in previous.iter_mut().enumerate() {
            *cell = j;
        }
        for i in 1..=a.len() {
            current[0] = i;
            let mut row_min = i;
            for j in 1..=b.len() {
                let cost = usize::from(a[i - 1] != b[j - 1]);
                let mut best = (previous[j] + 1).min(current[j - 1] + 1).min(previous[j - 1] + cost);
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    best = best.min(before[j - 2] + 1);
                }
                current[j] = best;
                row_min = row_min.min(best);
            }
            if row_min > max {
                return None;
            }
            std::mem::swap(before, previous);
            std::mem::swap(previous, current);
        }
        Some(previous[b.len()]).filter(|d| *d <= max)
    }
}

/// How many edits a word of this length may be away from its correction.
fn allowed_edits(word: &str) -> usize {
    match word.chars().count() {
        0..=3 => 0,
        4..=7 => 1,
        _ => 2,
    }
}

/// The best replacement for `word`: fewest edits, then most documents. A
/// word that is in the vocabulary is never replaced.
pub fn correct_word(vocabulary: &Vocabulary, word: &str) -> Option<String> {
    let max = allowed_edits(word);
    if max == 0 || vocabulary.binary_search_by(|(term, _)| term.as_str().cmp(word)).is_ok() {
        return None;
    }
    let chars: Vec<char> = word.chars().collect();
    let mut scratch = Distance::default();
    let mut best: Option<(usize, u64, &str)> = None;
    for (term, count) in vocabulary {
        // Byte lengths bound character lengths closely enough to skip most
        // terms before the real comparison.
        if term.len().abs_diff(word.len()) > max * 4 {
            continue;
        }
        let limit = best.map_or(max, |(distance, ..)| distance);
        if let Some(distance) = scratch.between(&chars, term, limit)
            && best.is_none_or(|(d, c, _)| distance < d || (distance == d && *count > c))
        {
            best = Some((distance, *count, term));
        }
    }
    best.map(|(_, _, term)| term.to_owned())
}

/// Corrects each of `words`, returning `None` when nothing changed.
pub fn correct(vocabulary: &Vocabulary, words: &[String]) -> Option<Correction> {
    let mut changes = Vec::new();
    let corrected: Vec<String> = words
        .iter()
        .map(|word| match correct_word(vocabulary, word) {
            Some(better) => {
                changes.push((word.clone(), better.clone()));
                better
            }
            None => word.clone(),
        })
        .collect();
    (!changes.is_empty()).then(|| Correction { text: corrected.join(" "), changes })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vocabulary(terms: &[(&str, u64)]) -> Vocabulary {
        let mut v: Vocabulary = terms.iter().map(|(t, n)| (t.to_string(), *n)).collect();
        v.sort();
        v
    }

    #[test]
    fn distances() {
        assert_eq!(edit_distance("kitten", "kitten", 2), Some(0));
        assert_eq!(edit_distance("kitten", "sitten", 2), Some(1));
        assert_eq!(edit_distance("kitten", "sitting", 3), Some(3));
        assert_eq!(edit_distance("kitten", "sitting", 2), None);
        assert_eq!(edit_distance("recieve", "receive", 1), Some(1), "a swap is one edit");
        assert_eq!(edit_distance("", "ab", 2), Some(2));
        assert_eq!(edit_distance("ab", "", 1), None);
        assert_eq!(edit_distance("naïve", "naive", 1), Some(1), "counted in characters, not bytes");
        assert_eq!(edit_distance("abc", "abcdef", 2), None);
    }

    #[test]
    fn completions_rank_by_frequency() {
        let v =
            vocabulary(&[("connect", 5), ("connection", 40), ("connected", 9), ("console", 7), ("zebra", 1)]);
        let texts = |prefix: &str, n| complete(&v, prefix, n).into_iter().map(|c| c.text).collect::<Vec<_>>();
        assert_eq!(texts("conn", 10), ["connection", "connected", "connect"]);
        assert_eq!(texts("con", 2), ["connection", "connected"]);
        assert_eq!(texts("", 2), ["connection", "connected"]);
        assert!(texts("x", 5).is_empty());
        assert_eq!(complete(&v, "zeb", 5), [Completion { text: "zebra".into(), doc_count: 1 }]);
        assert!(complete(&Vocabulary::new(), "a", 5).is_empty());
    }

    #[test]
    fn corrections_prefer_fewer_edits_then_frequency() {
        let v = vocabulary(&[
            ("connection", 40),
            ("collection", 90),
            ("refused", 12),
            ("refuse", 30),
            ("the", 500),
        ]);
        assert_eq!(correct_word(&v, "conection").as_deref(), Some("connection"));
        assert_eq!(correct_word(&v, "refusedd").as_deref(), Some("refused"));
        // Known words and very short words are left alone.
        assert_eq!(correct_word(&v, "refuse"), None);
        assert_eq!(correct_word(&v, "teh"), None);
        assert_eq!(correct_word(&v, "zzzzzzzz"), None);
        // Equal distance: the more frequent term wins.
        let v = vocabulary(&[("cart", 3), ("card", 80)]);
        assert_eq!(correct_word(&v, "carx").as_deref(), Some("card"));
    }

    #[test]
    fn correcting_a_phrase_reports_what_changed() {
        let v = vocabulary(&[("connection", 40), ("refused", 12), ("by", 9)]);
        let words: Vec<String> = ["conection", "refused", "bye"].iter().map(|s| s.to_string()).collect();
        let fixed = correct(&v, &words).unwrap();
        assert_eq!(fixed.text, "connection refused bye");
        assert_eq!(fixed.changes, [("conection".to_string(), "connection".to_string())]);
        assert_eq!(correct(&v, &words[1..2]), None);
    }
}
