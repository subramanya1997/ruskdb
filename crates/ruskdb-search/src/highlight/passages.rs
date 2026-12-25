//! Fragments made of whole sentences, the best of which are shown: the
//! `unified` highlighter.
//!
//! A passage is the sentence of a mark and those after it that still fit, or
//! a part of a long sentence around the mark. It is scored as if it were a
//! document of its own.

use std::ops::Range;

use super::boundaries::{Sentences, word_after, word_before};
use super::{Few, Fragment, Mark};

/// How fast more of the same word stops to count, and what long passages
/// lose, as in the scores of documents.
const K1: f32 = 1.2;
const B: f32 = 0.75;
/// How long passages are taken to be on average.
const AVERAGE: f32 = 87.0;

/// How long a text is for clients, who count UTF-16 units.
pub(super) fn units(text: &str) -> usize {
    match text.is_ascii() {
        true => text.len(),
        false => text.chars().map(char::len_utf16).sum(),
    }
}

/// Whether a text has more than so many units. Takes no longer for a long
/// one.
fn is_longer(text: &str, most: usize) -> bool {
    // No character has more than three bytes for a unit.
    text.len() > most && (text.len() / 3 > most || units(text) > most)
}

/// The place so many units before the end of a text.
pub(super) fn back(text: &str, mut left: usize) -> usize {
    let mut at = text.len();
    for (n, c) in text.char_indices().rev() {
        if left == 0 {
            break;
        }
        left = left.saturating_sub(c.len_utf16());
        at = n;
    }
    at
}

/// The place so many units after the beginning of a text.
pub(super) fn forth(text: &str, mut left: usize) -> usize {
    for (n, c) in text.char_indices() {
        if left < c.len_utf16() {
            return n;
        }
        left -= c.len_utf16();
    }
    text.len()
}

/// How a text is cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cut {
    /// Into whole sentences, as many as fit into so many units, and longer
    /// ones between words. Without a size, into single sentences.
    Sentences(Option<usize>),
    /// Into single words.
    Words,
}

/// Cuts a value into passages around its marks, which are in order.
pub(super) fn passages(text: &str, marks: &[Mark], cut: Cut) -> Few<Fragment> {
    let mut out: Few<Fragment> = Few::new();
    let mut sentences = match cut {
        Cut::Sentences(size) => Some((Sentences::new(text), size)),
        Cut::Words => None,
    };
    // Where the last passage ended before its mark made it longer.
    let mut floor = 0;
    let mut next = 0;
    while let Some(mark) = marks.get(next) {
        let (start, end) = match &mut sentences {
            None => (word_before(text, floor, mark.start + 1), word_after(text, floor, mark.start)),
            Some((sentences, size)) => {
                let marked = &text[mark.start..mark.end];
                // A phrase may go from one sentence into the next. It belongs to
                // the one that has what is just before its middle, and a single
                // sentence goes on if the middle is at its end.
                let half = units(marked) / 2;
                let middle = mark.start + forth(marked, half.max(1));
                match (sentences.at(mark.start + forth(marked, half.max(1) - 1)), *size) {
                    ((start, _), None) => (start, sentences.at(mark.start + forth(marked, half)).1),
                    ((start, end), Some(size)) if is_longer(&text[start..end], size) => {
                        around(text, middle, size, start.max(floor), end)
                    }
                    ((start, _), Some(size)) => (start, with_following(text, sentences, start, size)),
                }
            }
        };
        floor = end;
        let shown = out.last().map_or(0, |last| last.end);
        // It may also be longer than what is to be shown around its middle.
        let (start, end) = (start.min(mark.start).max(shown), end.max(mark.end));
        let first = next;
        next += marks[next..].iter().take_while(|mark| mark.start < end).count().max(1);
        out.push(Fragment { start, end, marks: first..next, score: 0.0 });
    }
    out
}

/// Where a passage ends that has the present sentence and as many as fit
/// after it.
fn with_following(text: &str, sentences: &mut Sentences<'_>, start: usize, size: usize) -> usize {
    if !is_longer(&text[start..], size) {
        sentences.join_to(text.len());
        return text.len();
    }
    loop {
        let end = sentences.end();
        let left = start.saturating_add(size.saturating_mul(3)).saturating_sub(end);
        match sentences.following(left) {
            Some(following) if !is_longer(&text[start..following], size) => sentences.join_to(following),
            _ => return end,
        }
    }
}

/// About as much of a long sentence as wanted, around the middle of a mark.
fn around(text: &str, middle: usize, size: usize, floor: usize, ceiling: usize) -> (usize, usize) {
    let start = floor + back(&text[floor..middle.max(floor)], size);
    let start = word_before(text, floor, start);
    let left = size.saturating_sub(units(&text[start..middle.max(start)]));
    let middle = middle.min(ceiling);
    let end = middle + forth(&text[middle..ceiling], left);
    (start, word_after(text, start, end).min(ceiling))
}

/// The field that passages are scored within.
pub(super) struct Whole {
    /// How many units it has.
    pub units: usize,
    /// How often it has each word, by the key of its marks. Matches of a
    /// query are taken to occur once.
    pub counts: Option<Vec<u32>>,
}

/// Scores the passages of a value that begins `offset` units into the field.
pub(super) fn score(text: &str, passages: &mut [Fragment], marks: &[Mark], offset: usize, whole: &Whole) {
    // The length of the field says how many passages it has.
    let count = 1.0 + whole.units as f32 / AVERAGE;
    let weight = |key: u32| {
        let times = whole.counts.as_ref().map_or(1, |counts| counts[key as usize]);
        (K1 + 1.0) * (1.0 + (count + 0.5) / (times as f32 + 0.5)).ln()
    };
    let (mut at, mut start) = (0, offset);
    let mut keys: Vec<u32> = Vec::new();
    for passage in passages {
        start += units(&text[at..passage.start]);
        at = passage.start;
        let length = units(&text[passage.start..passage.end]) as f32;
        let norm = K1 * ((1.0 - B) + B * (length / AVERAGE));
        keys.clear();
        keys.extend(marks[passage.marks.clone()].iter().map(|mark| mark.key));
        keys.sort_unstable();
        let each = keys.chunk_by(PartialEq::eq).map(|same| (same[0], same.len() as f32));
        let sum: f32 = each.map(|(key, often)| weight(key) * (often / (often + norm))).sum();
        // What a text is about tends to be said at its beginning.
        passage.score = sum * (1.0 + 1.0 / (AVERAGE + start as f32).ln());
    }
}

/// What to show of a value in which nothing is marked: up to the end of the
/// word that so many units end in.
pub(super) fn beginning(text: &str, size: usize) -> Range<usize> {
    let end = forth(text, size);
    0..if end < text.len() { word_after(text, 0, end) } else { end }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Marks every `x` and shows the passages.
    fn cut(text: &str, how: Cut) -> Vec<String> {
        let marks: Vec<Mark> =
            text.match_indices('x').map(|(start, _)| Mark { start, end: start + 1, key: 0 }).collect();
        let shown =
            |passage: &Fragment| format!("{}:{}", &text[passage.start..passage.end], passage.marks.len());
        passages(text, &marks, how).iter().map(shown).collect()
    }

    #[test]
    fn sentences_go_together_as_far_as_they_fit() {
        let text = "Alpha. Beta x. Gamma. Delta x x. Omega.";
        assert_eq!(cut(text, Cut::Sentences(None)), ["Beta x. :1", "Delta x x. :2"]);
        assert_eq!(cut(text, Cut::Sentences(Some(15))), ["Beta x. Gamma. :1", "Delta x x. :2"]);
        assert_eq!(cut(text, Cut::Sentences(Some(100))), ["Beta x. Gamma. Delta x x. Omega.:3"]);
        assert_eq!(cut(text, Cut::Words), ["x:1", "x:1", "x:1"]);
    }

    #[test]
    fn long_sentences_are_cut_between_words() {
        let text = "zero one two three x four five seven eight nine ten x eleven twelve";
        assert_eq!(
            cut(text, Cut::Sentences(Some(18))),
            ["zero one two three x :1", "seven eight nine ten x :1"]
        );
        // Characters count, not bytes.
        let wide = text.replace('e', "\u{4e00}");
        let cut_wide = cut(&wide, Cut::Sentences(Some(18)));
        assert_eq!(cut_wide.len(), 2);
        assert!(cut_wide.iter().all(|passage| passage.chars().count() < 30), "{cut_wide:?}");
    }

    #[test]
    fn a_phrase_longer_than_a_fragment_is_shown_whole() {
        let text = "some words before a rather long phrase of many words and others after it";
        let start = text.find("a rather").unwrap();
        let end = text.find(" and").unwrap();
        for size in 0..80 {
            let found = passages(text, &[Mark { start, end, key: 0 }], Cut::Sentences(Some(size)));
            assert_eq!(found.len(), 1);
            assert!(found[0].start <= start && found[0].end >= end, "{size}: {:?}", found[0]);
        }
    }

    #[test]
    fn a_phrase_belongs_to_the_sentence_of_its_middle() {
        let text = "Alpha beta. One a! bcdef two. Omega.";
        let mark = Mark { start: text.find("a!").unwrap(), end: text.find(" two").unwrap(), key: 0 };
        for size in [None, Some(12), Some(11)] {
            let found = passages(text, &[mark], Cut::Sentences(size));
            assert_eq!(&text[found[0].start..found[0].end], "a! bcdef two. ", "{size:?}");
        }
        // The middle is the first letter of the second sentence.
        for (marked, size, expected) in [
            ("abc! def", None, "One abc! def"),
            ("a! bbb", None, "One a! bbb two. "),
            ("a! bbb", Some(14), "One a! bbb"),
        ] {
            let text = format!("Alpha beta. One {marked} two. Omega.");
            let start = text.find(marked).unwrap();
            let mark = Mark { start, end: start + marked.len(), key: 0 };
            let found = passages(&text, &[mark], Cut::Sentences(size));
            assert_eq!(&text[found[0].start..found[0].end], expected, "{marked} {size:?}");
        }
    }

    #[test]
    fn a_word_at_the_beginning_counts_more() {
        let text = "x a. Bb x.";
        let marks = [Mark { start: 0, end: 1, key: 0 }, Mark { start: 8, end: 9, key: 0 }];
        let mut found = passages(text, &marks, Cut::Sentences(None));
        score(text, &mut found, &marks, 0, &Whole { units: text.len(), counts: None });
        assert!(found[0].score > found[1].score);
        let mut later = passages(text, &marks, Cut::Sentences(None));
        score(text, &mut later, &marks, 1000, &Whole { units: 2000, counts: None });
        assert!(later[0].score != found[0].score);
    }

    #[test]
    fn a_rare_word_counts_more_if_words_are_counted() {
        let text = "x x. Bb x. Cc y.";
        let marks = [(0, 0), (2, 0), (8, 0), (14, 1)].map(|(start, key)| Mark { start, end: start + 1, key });
        let best = |counts| {
            let mut found = passages(text, &marks, Cut::Sentences(None));
            score(text, &mut found, &marks, 0, &Whole { units: text.len(), counts });
            found.iter().max_by(|a, b| a.score.total_cmp(&b.score)).unwrap().start
        };
        assert_eq!(best(None), 0);
        assert_eq!(best(Some(vec![3, 1])), text.find("Cc").unwrap());
    }

    #[test]
    fn beginnings_end_with_a_word() {
        for (size, expected) in [(0, "one"), (2, "one"), (3, "one "), (4, "one two"), (99, "one two")] {
            assert_eq!(&"one two"[beginning("one two", size)], expected, "{size}");
        }
    }
}
