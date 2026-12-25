//! Fragments of a fixed size with the marks in the middle, moved to the
//! nearest boundary: the `fvh` highlighter.

use std::ops::Range;

use super::boundaries::{Sentences, word_before, word_end};
use super::passages::{back, forth, units};
use super::{Fragment, Mark};

/// Where a fragment may begin and end.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Edges {
    /// At one of these characters, if there is one within so many.
    Chars(Vec<char>, usize),
    Sentences,
    Words,
}

/// Looks for the edges of one fragment after the other, from the front of a
/// text to the back.
enum Seeker<'a> {
    Chars(&'a [char], usize),
    Sentences { starts: Sentences<'a>, ends: Sentences<'a> },
    Words { start: usize, end: usize },
}

impl<'a> Seeker<'a> {
    fn new(text: &'a str, edges: &'a Edges) -> Self {
        match edges {
            Edges::Chars(chars, most) => Self::Chars(chars, *most),
            Edges::Sentences => Self::Sentences { starts: Sentences::new(text), ends: Sentences::new(text) },
            Edges::Words => Self::Words { start: 0, end: 0 },
        }
    }

    fn start(&mut self, text: &str, at: usize) -> usize {
        match self {
            _ if at == 0 => 0,
            Self::Chars(chars, most) => {
                let mut before = text[..at].char_indices().rev();
                match before.by_ref().take(*most).find(|(_, c)| chars.contains(c)) {
                    Some((n, c)) => n + c.len_utf8(),
                    None if before.next().is_none() => 0,
                    None => at,
                }
            }
            Self::Sentences { starts, .. } => starts.at(at - 1).0,
            Self::Words { start, .. } => {
                // As if the text ended here, which may part a word.
                *start = word_before(&text[..at], *start, at);
                *start
            }
        }
    }

    fn end(&mut self, text: &str, at: usize) -> usize {
        match self {
            Self::Chars(chars, most) => {
                let mut after = text[at..].char_indices().take(*most);
                after.find(|(_, c)| chars.contains(c)).map_or(at, |(n, _)| at + n)
            }
            Self::Sentences { ends, .. } => ends.at(at).1,
            Self::Words { end, .. } => {
                if *end <= at {
                    *end = word_end(text, at);
                }
                *end
            }
        }
    }

    /// The same for a value that ends at `last`, with the space after it.
    fn end_within(&mut self, text: &str, at: usize, last: usize) -> usize {
        if at > last { last } else { self.end(&text[..last + 1], at).min(last + 1) }
    }
}

/// Windows of `size` units over the marks of a text, at most so many. One
/// that reaches the space after the last value ends beyond that value. The
/// marks are in order and do not overlap. While looking for more marks that
/// fit into a window, a `margin` is left before the first. There is none for
/// a longer mark if it `has_gaps`.
pub(super) fn windows(
    text: &str,
    marks: &[Mark],
    has_gaps: impl Fn(&Mark) -> bool,
    size: usize,
    margin: usize,
    most: usize,
) -> Vec<Fragment> {
    let mut out: Vec<Fragment> = Vec::new();
    // Where the last window ends.
    let mut floor = 0;
    let mut next = 0;
    while let Some(mark) = marks.get(next).filter(|_| out.len() < most) {
        if mark.start < floor || (has_gaps(mark) && units(&text[mark.start..mark.end]) > size) {
            next += 1;
            continue;
        }
        let start = floor + back(&text[floor..mark.start], margin);
        let end = mark.end.max(start + forth(&text[start..], size));
        let inside = 1 + marks[next + 1..].iter().take_while(|mark| mark.end <= end).count();
        let last = marks[next + inside - 1].end;
        let length = units(&text[mark.start..last]);
        let start = floor + back(&text[floor..mark.start], size.saturating_sub(length) / 2);
        let end = start + forth(&text[start..], length.max(size));
        out.push(Fragment { start, end, marks: next..next + inside, score: 0.0 });
        floor = end;
        next += inside;
    }
    out
}

/// Fragments of a text that is the values of a field, each with a space
/// after it, `values` being where they are. A window over several values is a
/// fragment of each that has a mark. It may begin in a value before, as the
/// edge is looked for in the whole text, but it ends with its own.
pub(super) fn fragments(
    text: &str,
    values: &[(usize, usize)],
    windows: Vec<Fragment>,
    marks: &[Mark],
    weights: impl Fn(u32) -> f32,
    edges: &Edges,
) -> Vec<Fragment> {
    let mut out = Vec::with_capacity(windows.len());
    let mut seeker = Seeker::new(text, edges);
    let mut from = 0;
    for window in windows {
        while values.get(from).is_some_and(|(_, end)| *end < window.start) {
            from += 1;
        }
        for (start, end) in values[from..].iter().take_while(|(start, _)| *start < window.end) {
            let before = |mark: &Mark| mark.start < *start;
            let first = window.marks.start + marks[window.marks.clone()].partition_point(before);
            let within = |mark: &Mark| mark.start <= *end;
            let last = window.marks.start + marks[window.marks.clone()].partition_point(within);
            if first >= last {
                continue;
            }
            let score = marks[first..last].iter().map(|mark| weights(mark.key)).sum();
            out.push(Fragment {
                start: seeker.start(text, window.start.max(*start)),
                end: seeker.end_within(text, window.end, *end),
                marks: first..last,
                score,
            });
        }
    }
    out
}

/// What to show if nothing is marked, of a text that is the first value of a
/// field with a space after it. Of several values, the first has to be long
/// enough.
pub(super) fn beginning(text: &str, size: usize, edges: &Edges, several: bool) -> Option<Range<usize>> {
    let value = text.len() - 1;
    let is_longer = units(&text[..value]) < size;
    if is_longer && several {
        return None;
    }
    let end = Seeker::new(text, edges).end_within(text, forth(text, size), value);
    (end > 0 || (value == 0 && !several)).then_some(0..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(text: &str, words: &[&str], size: usize, edges: &Edges) -> Vec<String> {
        let mut marks: Vec<Mark> = words
            .iter()
            .enumerate()
            .flat_map(|(key, word)| {
                let places = text.match_indices(word);
                places.map(move |(start, _)| Mark { start, end: start + word.len(), key: key as u32 })
            })
            .collect();
        marks.sort_unstable();
        let spaced = format!("{text} ");
        let found =
            windows(&spaced, &marks, |mark| spaced[mark.start..mark.end].contains('-'), size, 6, usize::MAX);
        // Two values with a bar for the space between them.
        let values = match text.find('|') {
            Some(bar) => vec![(0, bar), (bar + 1, text.len())],
            None => vec![(0, text.len())],
        };
        let found = fragments(&spaced, &values, found, &marks, |_| 1.0, edges);
        found.iter().map(|fragment| spaced[fragment.start..fragment.end].to_string()).collect()
    }

    #[test]
    fn windows_have_their_marks_in_the_middle() {
        let text = "one two three four five six seven eight nine ten eleven twelve";
        let chars = Edges::Chars(vec![' '], 20);
        assert_eq!(shown(text, &["six"], 18, &chars), ["four five six seven eight"]);
        assert_eq!(shown(text, &["six", "eight"], 18, &chars), ["four five six seven eight"]);
        assert_eq!(shown(text, &["one", "twelve"], 18, &chars), ["one two three four", "eleven twelve"]);
        assert_eq!(shown(text, &["six"], 18, &Edges::Chars(vec!['x'], 3)).len(), 1);
        // The end of the text is as good as a space.
        assert_eq!(shown("one two three four fiveandmore", &["two"], 18, &chars), ["one two three four"]);
        assert_eq!(shown("one two three fourandmore", &["two"], 18, &chars), ["one two three fourandmore"]);
        // What is longer than a window is shown if it has no gaps.
        let text = "one two three - four five six";
        assert_eq!(shown(text, &["three - four", "five"], 18, &chars), ["two three - four five"]);
        assert_eq!(shown(text, &["three - four"], 11, &chars), [""; 0]);
        assert_eq!(shown(text, &["three - four", "five"], 11, &chars), ["four five six"]);
        assert_eq!(shown(text, &["one two three"], 11, &chars), ["one two three"]);
    }

    #[test]
    fn a_fragment_ends_with_its_value() {
        let text = "One. Two x three|four x five. Six";
        let chars = Edges::Chars(vec![' ', '|'], 20);
        assert_eq!(shown(text, &["x"], 60, &chars), ["One. Two x three", "four x five. Six"]);
        let dots = Edges::Chars(vec!['.'], 20);
        assert_eq!(shown(text, &["x"], 60, &dots), ["One. Two x three", " Two x three|four x five. Six"]);
    }

    #[test]
    fn a_beginning_fits_into_the_first_value() {
        let chars = Edges::Chars(vec![' '], 20);
        let found = |size, several| beginning("one two ", size, &chars, several);
        assert_eq!((found(5, false), found(5, true)), (Some(0..7), Some(0..7)));
        assert_eq!((found(7, true), found(8, true), found(8, false)), (Some(0..7), None, Some(0..7)));
        assert_eq!((beginning(" ", 5, &chars, false), beginning(" ", 5, &chars, true)), (Some(0..0), None));
    }

    #[test]
    fn windows_end_with_sentences_or_words() {
        let text = "One. Two words more here. Three x more words. Four and so on. Five.";
        let found = shown(text, &["x"], 18, &Edges::Sentences);
        assert_eq!(found.len(), 1);
        assert!(found[0].contains(" x ") && found[0].ends_with(". "), "{found:?}");
        assert!(shown(text, &["x"], 18, &Edges::Words)[0].contains(" x "));
        // The space after a value is one more word of the text.
        assert_eq!(shown("one x two three four", &["x"], 20, &Edges::Words), ["one x two three four "]);
        assert_eq!(shown("one x two three four", &["x"], 21, &Edges::Words), ["one x two three four"]);
    }
}
