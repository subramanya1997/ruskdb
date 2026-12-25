//! How alike two words are.

/// A measure from 0, for words with nothing in common, to 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Likeness {
    /// By the edits between them, where swapping two neighbouring letters is
    /// one, for each letter of the shorter word.
    Edits,
    /// By the edits without swaps, for each letter of the longer word.
    PlainEdits,
    /// By letters that both have in about the same place, and by how they
    /// start.
    JaroWinkler,
    /// By the pairs of neighbouring letters that both have.
    Pairs,
}

impl Likeness {
    pub fn named(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "internal" | "damerau_levenshtein" => Some(Self::Edits),
            "levenshtein" => Some(Self::PlainEdits),
            "jaro_winkler" => Some(Self::JaroWinkler),
            "ngram" => Some(Self::Pairs),
            _ => None,
        }
    }

    /// Compares two words that are `edits` edits apart, swaps included.
    pub fn of(self, a: &str, b: &str, edits: usize) -> f32 {
        let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        let (shorter, longer) = (a.len().min(b.len()), a.len().max(b.len()));
        if shorter == 0 {
            return if longer == 0 { 1.0 } else { 0.0 };
        }
        match self {
            Self::Edits => 1.0 - edits as f32 / shorter as f32,
            Self::PlainEdits => 1.0 - cheapest(&a, &b, |x, y| f32::from(x != y)) / longer as f32,
            Self::JaroWinkler => jaro_winkler(&a, &b),
            Self::Pairs if shorter == 1 => {
                a.iter().zip(&b).filter(|(x, y)| x == y).count() as f32 / longer as f32
            }
            Self::Pairs => 1.0 - pairs(&a, &b) / longer as f32,
        }
    }
}

/// What it costs at least to turn one list into the other, if adding or
/// dropping an item costs 1.
fn cheapest<T: Copy>(a: &[T], b: &[T], replace: impl Fn(T, T) -> f32) -> f32 {
    let mut row: Vec<f32> = (0..=a.len()).map(|n| n as f32).collect();
    for (at, &y) in b.iter().enumerate() {
        let mut diagonal = std::mem::replace(&mut row[0], at as f32 + 1.0);
        for (i, &x) in a.iter().enumerate() {
            let replaced = diagonal + replace(x, y);
            diagonal = row[i + 1];
            row[i + 1] = replaced.min(diagonal + 1.0).min(row[i] + 1.0);
        }
    }
    row[a.len()]
}

/// Edits between the pairs of letters of two words. Replacing a pair costs
/// half if one of its letters stays. The first letter forms a pair with the
/// start of the word, which counts only against another letter.
fn pairs(a: &[char], b: &[char]) -> f32 {
    let of = |word: &[char]| -> Vec<(Option<char>, char)> {
        let before = std::iter::once(None).chain(word.iter().copied().map(Some));
        before.zip(word.iter().copied()).collect()
    };
    cheapest(&of(a), &of(b), |x, y| {
        let last = f32::from(x.1 != y.1);
        match (x.0, y.0) {
            (None, None) => last,
            (x, y) => (f32::from(x != y) + last) / 2.0,
        }
    })
}

fn jaro_winkler(a: &[char], b: &[char]) -> f32 {
    /// Words less alike than this get nothing for how they start.
    const ALIKE: f32 = 0.7;
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let reach = (long.len() / 2).saturating_sub(1);
    let mut taken = vec![false; long.len()];
    let mut matched = Vec::new();
    for (at, letter) in short.iter().enumerate() {
        let around = at.saturating_sub(reach)..(at + reach + 1).min(long.len());
        if let Some(found) = around.into_iter().find(|&i| !taken[i] && long[i] == *letter) {
            taken[found] = true;
            matched.push(*letter);
        }
    }
    if matched.is_empty() {
        return 0.0;
    }
    let others = long.iter().zip(&taken).filter(|(_, taken)| **taken).map(|(letter, _)| letter);
    let swapped = matched.iter().zip(others).filter(|(x, y)| x != y).count() / 2;
    let same = matched.len() as f32;
    let jaro = (same / a.len() as f32 + same / b.len() as f32 + (same - swapped as f32) / same) / 3.0;
    let start = short.iter().zip(long).take_while(|(x, y)| x == y).count() as f32;
    match jaro < ALIKE {
        true => jaro,
        false => jaro + (1.0 / long.len() as f32).min(0.1) * start * (1.0 - jaro),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_compared_in_each_way() {
        let compared = [
            ("knihgt", "knight", 1, [0.83333, 0.66667, 0.96111, 0.66667]),
            ("knihgt", "knights", 2, [0.66667, 0.57143, 0.92778, 0.57143]),
            ("lancelto", "lancelot", 1, [0.875, 0.75, 0.98333, 0.8125]),
            ("lancelto", "lancelots", 2, [0.75, 0.77778, 0.96852, 0.77778]),
            ("robn", "robin", 1, [0.75, 0.8, 0.95333, 0.7]),
            ("robn", "robbin", 2, [0.5, 0.66667, 0.92222, 0.58333]),
        ];
        let kinds = [Likeness::Edits, Likeness::PlainEdits, Likeness::JaroWinkler, Likeness::Pairs];
        for (a, b, edits, expected) in compared {
            for (kind, expected) in kinds.into_iter().zip(expected) {
                let found = kind.of(a, b, edits);
                assert!((found - expected).abs() < 1e-4, "{kind:?} of {a} and {b}: {found}");
            }
        }
        for kind in kinds {
            assert_eq!(kind.of("same", "same", 0), 1.0);
            assert_eq!(kind.of("", "x", 1), 0.0);
        }
    }
}
