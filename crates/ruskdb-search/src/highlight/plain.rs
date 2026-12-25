//! Fragments that are cut after so many characters, wherever that is in a
//! sentence: the `plain` highlighter.

use std::ops::Range;

use super::passages::{forth, units};
use super::{Fragment, Mark};

/// Cuts a value into fragments and returns those with marks, each with its
/// number among all of them, and how many there are. `words` is where the
/// words of the value are, in order, and the marks are in order as well.
/// Unless the fragmenter is `simple`, the last fragment is not much shorter
/// than the others.
pub(super) fn fragments(
    text: &str,
    words: &[Range<usize>],
    marks: &[Mark],
    weights: &[f32],
    size: usize,
    simple: bool,
) -> (Vec<(usize, Fragment)>, usize) {
    let length = units(text);
    let mut out = Vec::new();
    let (mut number, mut start, mut first) = (0, 0, 0);
    let mut add = |number: usize, start: usize, end: usize, first: &mut usize| {
        let inside = marks[*first..].iter().take_while(|mark| mark.end <= end || end == text.len()).count();
        if inside > 0 {
            let marks_inside = *first..*first + inside;
            let score = worth(&marks[marks_inside.clone()], weights);
            out.push((number, Fragment { start, end, marks: marks_inside, score }));
            *first += inside;
        }
    };
    let (mut last, mut at, mut end) = (0, 0, 0);
    for word in words {
        // Words that overlap stay together.
        if word.start < last {
            last = last.max(word.end);
            continue;
        }
        end += units(&text[at..word.end]);
        at = word.end;
        // The word that goes past the end of a fragment begins the next.
        if end >= size.saturating_mul(number + 1) && (simple || length - end >= size / 2) {
            add(number, start, last, &mut first);
            (number, start) = (number + 1, last);
        }
        last = word.end;
    }
    add(number, start, text.len(), &mut first);
    (out, number + 1)
}

/// What the different things that are marked count together.
fn worth(marks: &[Mark], weights: &[f32]) -> f32 {
    let mut keys: Vec<u32> = marks.iter().map(|mark| mark.key).collect();
    keys.sort_unstable();
    keys.dedup();
    keys.into_iter().map(|key| weights[key as usize]).sum()
}

/// What to show of a value in which nothing is marked: the words that fit
/// into so many units, or nothing if there are none.
pub(super) fn beginning(text: &str, words: &[Range<usize>], size: usize) -> Option<Range<usize>> {
    let most = forth(text, size);
    match words.iter().position(|word| word.end > most) {
        None => Some(0..text.len()),
        Some(0) => None,
        Some(n) => Some(0..words[n - 1].end),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<Range<usize>> {
        let mut at = 0;
        let word = |word: &str| {
            let start = at;
            at += word.len() + 1;
            start..start + word.len()
        };
        text.split(' ').map(word).collect()
    }

    fn cut(text: &str, size: usize, simple: bool) -> (Vec<(usize, &str, f32)>, usize) {
        let marked = |word: &Range<usize>| match &text[word.clone()] {
            "x" => Some(0),
            "y" => Some(1),
            _ => None,
        };
        let words = words(text);
        let marks = words
            .iter()
            .filter_map(|word| Some(Mark { start: word.start, end: word.end, key: marked(word)? }));
        let (found, count) = fragments(text, &words, &marks.collect::<Vec<_>>(), &[1.0, 3.0], size, simple);
        let shown = |(number, one): (usize, Fragment)| (number, &text[one.start..one.end], one.score);
        (found.into_iter().map(shown).collect(), count)
    }

    #[test]
    fn a_fragment_ends_before_the_word_that_is_too_much() {
        let text = "one x three four x y seven x x";
        let (found, count) = cut(text, 10, true);
        let expected = [(0, "one x", 1.0), (1, " three four x", 1.0), (2, " y seven x", 4.0), (3, " x", 1.0)];
        assert_eq!((&found[..], count), (&expected[..], 4));
        // Less than half a fragment is no fragment.
        assert_eq!(cut("one two x four", 10, false), (vec![(0, "one two x four", 1.0)], 1));
        assert_eq!(cut("one two x four five", 10, false), (vec![(0, "one two x", 1.0)], 2));
        assert_eq!(cut("one two", 3, false).0, []);
    }

    #[test]
    fn a_beginning_has_whole_words() {
        let text = "one two.";
        let words = [0..3, 4..7];
        for (size, expected) in [(2, None), (3, Some("one")), (6, Some("one")), (7, Some("one two."))] {
            assert_eq!(beginning(text, &words, size).map(|range| &text[range]), expected, "{size}");
        }
    }
}
