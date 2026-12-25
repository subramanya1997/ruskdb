//! Fields with the same value in every document of an index. What a clause
//! says of one holds for all documents or for none.

use ruskdb_common::Result;
use ruskdb_split::ConstantField;
use tantivy::query::{AllQuery, EmptyQuery, Query};

use crate::fuzzy::Reach;

/// All documents, each as good as the other, if the field has a value and
/// it passes the `test`.
pub(super) fn all_if(
    field: &ConstantField,
    test: impl FnOnce(&str) -> Result<bool>,
) -> Result<Box<dyn Query>> {
    let passes = field.value().map(test).transpose()?.unwrap_or(false);
    Ok(if passes { Box::new(AllQuery) } else { Box::new(EmptyQuery) })
}

/// More edits than anybody asks for.
const FAR: usize = usize::MAX / 2;

/// Whether `word` is one that stands in for a typed one.
pub(super) fn is_near(typed: &str, word: &str, reach: Reach) -> bool {
    let (typed, word): (Vec<char>, Vec<char>) = (typed.chars().collect(), word.chars().collect());
    let most = usize::from(reach.edits);
    let begins_alike = typed.iter().take(reach.same).eq(word.iter().take(reach.same));
    if !begins_alike || typed.len().abs_diff(word.len()) > most {
        return false;
    }
    // The edits between their beginnings, for each length of the typed one.
    // Those that differ in length by more than `most` cannot matter.
    let mut rows = [(); 3].map(|()| vec![FAR; word.len() + 1]);
    for i in 0..=typed.len() {
        rows.rotate_left(1);
        let [older, before, row] = &mut rows;
        let from = i.saturating_sub(most);
        if from > 0 {
            row[from - 1] = FAR;
        }
        for j in from..=(i + most).min(word.len()) {
            row[j] = match (i, j) {
                (0, edits) | (edits, 0) => edits,
                _ => {
                    let changed = usize::from(typed[i - 1] != word[j - 1]);
                    let least = (before[j - 1] + changed).min(before[j] + 1).min(row[j - 1] + 1);
                    let swapped = reach.swaps
                        && i > 1
                        && j > 1
                        && (typed[i - 2], typed[i - 1]) == (word[j - 1], word[j - 2]);
                    if swapped { least.min(older[j - 2] + 1) } else { least }
                }
            };
        }
    }
    rows[2][word.len()] <= most
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_near_a_typed_one() {
        let near = |typed: &str, word: &str, edits: u8, same: usize, swaps: bool| {
            is_near(typed, word, Reach { same, swaps, ..Reach::edits(edits) })
        };
        for (typed, word, edits) in [
            ("", "", 0),
            ("same", "same", 0),
            ("", "ab", 2),
            ("kitten", "sitten", 1),
            ("form", "from", 1),
            ("flaw", "lawn", 2),
            ("abcdef", "bcdefg", 2),
            ("größe", "grose", 2),
        ] {
            for most in 0..=2 {
                assert_eq!(near(typed, word, most, 0, true), edits <= most, "{typed} {word} {most}");
                assert_eq!(near(word, typed, most, 0, true), edits <= most, "{word} {typed} {most}");
            }
        }
        assert!(!near("kitten", "sitting", 2, 0, true) && !near("a", "abcd", 2, 0, true));
        assert!(near("form", "from", 2, 0, false) && !near("form", "from", 1, 0, false));
        assert!(near("abc", "abd", 1, 2, true) && !near("abc", "xbc", 1, 1, true));
        let long = "x".repeat(200_000);
        assert!(near(&long, &format!("{long}y"), 1, 0, true));
    }
}
