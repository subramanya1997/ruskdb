//! Fragments that are cut after so many characters, wherever that is in a
//! sentence: the `plain` highlighter.

use std::ops::Range;

use super::passages::{forth, units};
use super::{Fragment, Mark};
use crate::query::Span;
use crate::query::sought::{Marks, Together};

/// Cuts a value into fragments and returns those with marks, each with its
/// number among all of them, and how many there are. `words` are those of
/// the value. Unless the fragmenter is `simple`, the last fragment is not
/// much shorter than the others, and phrases are not cut.
pub(super) fn fragments(
    text: &str,
    words: &[Span],
    marks: &Marks,
    size: usize,
    simple: bool,
) -> (Vec<(usize, Fragment)>, usize) {
    let length = units(text);
    let mut out = Vec::new();
    let (mut number, mut start, mut first) = (0, 0, 0);
    let mut add = |number: usize, start: usize, end: usize, first: &mut usize| {
        let rest = marks.list[*first..].iter();
        let inside = rest.take_while(|mark| mark.end <= end || end == text.len()).count();
        if inside > 0 {
            let marks_inside = *first..*first + inside;
            let score = worth(&marks.list[marks_inside.clone()], &marks.weights);
            out.push((number, Fragment { start, end, marks: marks_inside, score }));
            *first += inside;
        }
    };
    let (mut last, mut at, mut end) = (0, 0, 0);
    // Elasticsearch counts positions from the second word on, and so keeps a
    // phrase together with the word after it, but not with its first one.
    let (mut position, mut held) = (-1, -1);
    for (n, word) in words.iter().enumerate() {
        // Words that overlap stay together.
        if word.range.start < last {
            last = last.max(word.range.end);
            continue;
        }
        end += units(&text[at..word.range.end]);
        at = word.range.end;
        // The word that goes past the end of a fragment begins the next. The
        // first of all begins nothing.
        if n > 0 {
            position += word.position as i64 - words[n - 1].position as i64;
            if simple || held <= position {
                held = end_of_phrase(&marks.phrases, n as u32, position).map_or(-1, |end| end + 1);
                if end >= size.saturating_mul(number + 1) && (simple || length - end >= size / 2) {
                    add(number, start, last, &mut first);
                    (number, start) = (number + 1, last);
                }
            }
        }
        last = word.range.end;
    }
    add(number, start, text.len(), &mut first);
    (out, number + 1)
}

/// The last position of the phrase that this word is one of and that begins
/// at `position`.
fn end_of_phrase(phrases: &[Together], word: u32, position: i64) -> Option<i64> {
    let mut with_word = phrases.iter().filter(|phrase| phrase.words.binary_search(&word).is_ok());
    with_word.find_map(|Together { stretches, .. }| {
        let next = stretches.partition_point(|(start, _)| i64::from(*start) < position);
        stretches.get(next).filter(|(start, _)| i64::from(*start) == position).map(|(_, end)| i64::from(*end))
    })
}

/// What the different things that are marked count together.
pub(super) fn worth(marks: &[Mark], weights: &[f32]) -> f32 {
    let mut keys: Vec<u32> = marks.iter().map(|mark| mark.key).collect();
    keys.sort_unstable();
    keys.dedup();
    keys.into_iter().map(|key| weights[key as usize]).sum()
}

/// What to show of a value in which nothing is marked: all of it if it has
/// no more than so many units, or else the words that fit, if any do.
pub(super) fn beginning(text: &str, words: &[Span], size: usize) -> Option<Range<usize>> {
    let most = forth(text, size);
    if most == text.len() {
        return Some(0..most);
    }
    words.iter().map(|word| word.range.end).take_while(|end| *end <= most).last().map(|end| 0..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<Span> {
        let mut at = 0;
        let word = |(position, word): (usize, &str)| {
            let start = at;
            at += word.len() + 1;
            Span { text: word.into(), position, range: start..start + word.len(), joined: false }
        };
        text.split(' ').enumerate().map(word).collect()
    }

    /// Marks every `x` and `y`, which are a phrase where one follows the
    /// other.
    fn cut(text: &str, size: usize, simple: bool) -> (Vec<(usize, &str, f32)>, usize) {
        let words = words(text);
        let marked = |word: &Span| ["x", "y"].iter().position(|marked| *marked == word.text);
        let mark = |word: &Span| {
            Some(Mark { start: word.range.start, end: word.range.end, key: marked(word)? as u32 })
        };
        let pairs = words.windows(2).zip(0..).filter(|(pair, _)| pair[0].text == "x" && pair[1].text == "y");
        let together = Together {
            words: words.iter().zip(0..).filter(|(word, _)| marked(word).is_some()).map(|(_, n)| n).collect(),
            stretches: pairs.map(|(_, n)| (n, n + 1)).collect(),
        };
        let marks = Marks {
            list: words.iter().filter_map(mark).collect(),
            weights: smallvec::smallvec![1.0, 3.0],
            phrases: vec![together],
            ..Marks::default()
        };
        let (found, count) = fragments(text, &words, &marks, size, simple);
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
        // The first word is not cut off from nothing.
        assert_eq!(cut("seventeen x two", 3, true).0, [(1, " x", 1.0)]);
    }

    #[test]
    fn a_phrase_stays_together_with_the_word_after_it() {
        let text = "one two x y three four five six";
        assert_eq!(cut(text, 12, false).0, [(0, "one two x y three", 4.0)]);
        assert_eq!(cut(text, 12, true).0, [(0, "one two x y", 4.0)]);
        assert_eq!(cut(text, 11, false).0, [(0, "one two x", 1.0), (1, " y three", 3.0)]);
    }

    #[test]
    fn a_beginning_has_whole_words() {
        let text = "one two.";
        let words = words("one two");
        for (size, expected) in
            [(2, None), (3, Some("one")), (6, Some("one")), (7, Some("one two")), (8, Some("one two."))]
        {
            assert_eq!(beginning(text, &words, size).map(|range| &text[range]), expected, "{size}");
        }
    }
}
