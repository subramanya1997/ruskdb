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
                *start = word_before(text, *start, at);
                *start
            }
        }
    }

    fn end(&mut self, text: &str, at: usize) -> usize {
        match self {
            _ if at >= text.len() => at,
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
}

/// Windows of `size` units over the marks of a text, at most so many. The
/// marks are in order and do not overlap. While looking for more marks that
/// fit into a window, a `margin` is left before the first.
pub(super) fn windows(
    text: &str,
    marks: &[Mark],
    size: usize,
    margin: usize,
    most: usize,
) -> Vec<Fragment> {
    let mut out: Vec<Fragment> = Vec::new();
    // Where the last window ends.
    let mut floor = 0;
    let mut next = 0;
    while let Some(mark) = marks.get(next).filter(|_| out.len() < most) {
        if mark.start < floor {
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

/// Fragments of a text that is the values of a field one after the other,
/// `values` being where each is in it. A window over several values is a
/// fragment of each that has a mark.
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
                start: seeker.start(text, window.start.max(*start)).max(*start),
                end: seeker.end(text, window.end.min(*end)).min(*end),
                marks: first..last,
                score,
            });
        }
    }
    out
}

/// What to show of a text in which nothing is marked.
pub(super) fn beginning(text: &str, size: usize, edges: &Edges) -> Range<usize> {
    0..Seeker::new(text, edges).end(text, forth(text, size))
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
        let found = windows(text, &marks, size, 6, usize::MAX);
        let found = fragments(text, &[(0, text.len())], found, &marks, |_| 1.0, edges);
        found.iter().map(|fragment| text[fragment.start..fragment.end].to_string()).collect()
    }

    #[test]
    fn windows_have_their_marks_in_the_middle() {
        let text = "one two three four five six seven eight nine ten eleven twelve";
        let chars = Edges::Chars(vec![' '], 20);
        assert_eq!(shown(text, &["six"], 18, &chars), ["four five six seven eight"]);
        assert_eq!(shown(text, &["six", "eight"], 18, &chars), ["four five six seven eight"]);
        assert_eq!(shown(text, &["one", "twelve"], 18, &chars), ["one two three four", "eleven twelve"]);
        assert_eq!(shown(text, &["six"], 18, &Edges::Chars(vec!['x'], 3)).len(), 1);
    }

    #[test]
    fn windows_end_with_sentences_or_words() {
        let text = "One. Two words more here. Three x more words. Four and so on. Five.";
        let found = shown(text, &["x"], 18, &Edges::Sentences);
        assert_eq!(found.len(), 1);
        assert!(found[0].contains(" x ") && found[0].ends_with(". "), "{found:?}");
        assert!(shown(text, &["x"], 18, &Edges::Words)[0].contains(" x "));
    }
}
