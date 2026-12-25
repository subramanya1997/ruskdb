//! Fragments that are cut after so many characters, wherever that is in a
//! sentence: the `plain` highlighter.

use super::passages::units;
use super::{Fragment, Mark};

/// Cuts a value into fragments and returns those with marks, each with its
/// number among all of them, and how many there are. `words` are the ends of
/// the words of the value in order, and the marks are in order as well.
/// Unless the fragmenter is `simple`, the last fragment is not much shorter
/// than the others.
pub(super) fn fragments(
    text: &str,
    words: &[usize],
    marks: &[Mark],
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
            let score = distinct(&marks[marks_inside.clone()]) as f32;
            out.push((number, Fragment { start, end, marks: marks_inside, score }));
            *first += inside;
        }
    };
    let (mut last, mut at, mut end) = (0, 0, 0);
    for word in words {
        end += units(&text[at..*word]);
        at = *word;
        // The word that goes past the end of a fragment begins the next.
        if end >= size.saturating_mul(number + 1) && (simple || length - end >= size / 2) {
            add(number, start, last, &mut first);
            (number, start) = (number + 1, last);
        }
        last = *word;
    }
    add(number, start, text.len(), &mut first);
    (out, number + 1)
}

/// How many different things are marked.
fn distinct(marks: &[Mark]) -> usize {
    let mut keys: Vec<u32> = marks.iter().map(|mark| mark.key).collect();
    keys.sort_unstable();
    keys.dedup();
    keys.len()
}
