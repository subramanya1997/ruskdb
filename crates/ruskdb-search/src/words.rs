//! The words of one field of one segment, in memory, laid out for finding
//! the ones a few edits away from a typed word.
//!
//! On disk the words are compressed in blocks, and because an edit may be
//! in the first letter, nearly every block can hold a match: finding the
//! neighbours of one word meant unpacking the whole dictionary. Here the
//! words lie one after another in order, each with the number of letters it
//! shares with the one before. Once the first letters of a word are too far
//! from the typed one, every following word that shares them is passed over
//! by looking at those numbers alone, sixty-four at a time.

use std::cmp::Ordering;
use std::sync::{Arc, LazyLock};

use levenshtein_automata::{DFA, Distance, LevenshteinAutomatonBuilder, SINK_STATE};
use tantivy::index::SegmentId;
use tantivy::postings::TermInfo;
use tantivy::schema::Field;
use tantivy::{InvertedIndexReader, SegmentReader};
use tantivy_fst::Automaton;

/// Memory for all of them together. The least used ones are dropped first.
const CACHE_BYTES: u64 = 384 << 20;
/// A field with more text than this in its words is searched on disk.
const MAX_BYTES: usize = 64 << 20;

/// Nothing for a field that has too many words.
type Cache = moka::sync::Cache<(SegmentId, Field), Option<Arc<Words>>>;

static CACHE: LazyLock<Cache> = LazyLock::new(|| {
    moka::sync::Cache::builder()
        .weigher(|_, words: &Option<Arc<Words>>| {
            words.as_ref().map_or(64, |w| u32::try_from(w.bytes_used()).unwrap_or(u32::MAX))
        })
        .max_capacity(CACHE_BYTES)
        .build()
});

/// One for each number of edits. Building these takes far longer than
/// using them.
static AUTOMATA: LazyLock<[LevenshteinAutomatonBuilder; 3]> =
    LazyLock::new(|| [0, 1, 2].map(|edits| LevenshteinAutomatonBuilder::new(edits, true)));

#[derive(Default)]
pub(crate) struct Words {
    text: Vec<u8>,
    /// Where each word ends in `text`.
    ends: Vec<u32>,
    /// How many bytes each word shares with the one before, up to 255.
    shared: Vec<u8>,
    /// How many documents hold each word.
    doc_freqs: Vec<u32>,
    /// Where the documents of each word start in the segment, and its
    /// positions. They end where those of the next word start.
    postings: Vec<u32>,
    positions: Vec<u32>,
}

/// A word found near the typed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Near {
    pub(crate) edits: u8,
    /// Position among the words.
    pub(crate) word: u32,
}

impl Words {
    /// The words of a field, read once and then kept. Nothing when there
    /// are too many of them.
    pub(crate) fn of(segment: &SegmentReader, field: Field) -> tantivy::Result<Option<Arc<Self>>> {
        CACHE
            .try_get_with((segment.segment_id(), field), || {
                let inverted = segment.inverted_index(field)?;
                Self::read(&inverted).map(|words| words.map(Arc::new))
            })
            .map_err(|e: Arc<tantivy::TantivyError>| (*e).clone())
    }

    /// The words of a field if they are in memory already.
    pub(crate) fn at_hand(segment: SegmentId, field: Field) -> Option<Arc<Self>> {
        CACHE.get(&(segment, field)).flatten()
    }

    fn read(inverted: &InvertedIndexReader) -> tantivy::Result<Option<Self>> {
        let dictionary = inverted.terms();
        let mut words = Self::default();
        let mut stream = dictionary.stream()?;
        let mut end = (0, 0);
        while stream.advance() {
            let info = stream.value();
            let start = (info.postings_range.start, info.positions_range.start);
            let follows = words.ends.is_empty() || start == end;
            end = (info.postings_range.end, info.positions_range.end);
            let fits = |end: usize| u32::try_from(end).is_ok();
            if !follows || !fits(end.0) || !fits(end.1) || words.text.len() > MAX_BYTES {
                return Ok(None);
            }
            words.push(stream.key(), info.doc_freq);
            words.postings.push(start.0 as u32);
            words.positions.push(start.1 as u32);
        }
        words.postings.push(end.0 as u32);
        words.positions.push(end.1 as u32);
        words.text.shrink_to_fit();
        for list in [&mut words.ends, &mut words.doc_freqs, &mut words.postings, &mut words.positions] {
            list.shrink_to_fit();
        }
        words.shared.shrink_to_fit();
        Ok(Some(words))
    }

    /// Where the documents of `word` are, if any document holds it.
    pub(crate) fn term_info(&self, word: &[u8]) -> Option<TermInfo> {
        let (mut from, mut to) = (0, self.ends.len());
        while from < to {
            let middle = (from + to) / 2;
            match self.bytes(middle).cmp(word) {
                Ordering::Less => from = middle + 1,
                Ordering::Greater => to = middle,
                Ordering::Equal => return Some(self.info(middle)),
            }
        }
        None
    }

    fn info(&self, word: usize) -> TermInfo {
        let range = |starts: &[u32]| starts[word] as usize..starts[word + 1] as usize;
        TermInfo {
            doc_freq: self.doc_freqs[word],
            postings_range: range(&self.postings),
            positions_range: range(&self.positions),
        }
    }

    /// Words must be added in order.
    fn push(&mut self, word: &[u8], doc_freq: u32) {
        let before = self.ends.len().checked_sub(1).map_or(&[][..], |last| self.bytes(last));
        let shared = before.iter().zip(word).take(255).take_while(|(a, b)| a == b).count();
        self.shared.push(shared as u8);
        self.text.extend_from_slice(word);
        self.ends.push(self.text.len() as u32);
        self.doc_freqs.push(doc_freq);
    }

    fn bytes_used(&self) -> usize {
        self.text.len() + self.ends.len() * 17 + 128
    }

    fn bytes(&self, word: usize) -> &[u8] {
        let start = word.checked_sub(1).map_or(0, |before| self.ends[before] as usize);
        &self.text[start..self.ends[word] as usize]
    }

    pub(crate) fn text(&self, word: u32) -> &str {
        std::str::from_utf8(self.bytes(word as usize)).unwrap_or_default()
    }

    pub(crate) fn doc_freq(&self, word: u32) -> u64 {
        u64::from(self.doc_freqs[word as usize])
    }

    /// Every word at most `edits` edits, two at most, from `typed`, where swapping two
    /// neighbouring letters is one edit. Stops after `limit` of them.
    pub(crate) fn near(&self, typed: &str, edits: u8, limit: usize) -> Vec<Near> {
        self.matching(&AUTOMATA[usize::from(edits.min(2))].build_dfa(typed), limit)
    }

    fn matching(&self, dfa: &DFA, limit: usize) -> Vec<Near> {
        let mut found = Vec::new();
        // The state after each letter of the current word.
        let mut states: Vec<u32> = vec![dfa.initial_state()];
        let mut at = 0;
        while at < self.ends.len() && found.len() < limit {
            // Only reached when the letters shared with the word before are
            // among those already followed.
            states.truncate(usize::from(self.shared[at]) + 1);
            let word = self.bytes(at);
            let mut lost = false;
            for &byte in &word[states.len() - 1..] {
                let next = dfa.transition(states[states.len() - 1], byte);
                if next == SINK_STATE {
                    lost = true;
                    break;
                }
                states.push(next);
            }
            if !lost {
                if let Distance::Exact(edits) = dfa.distance(states[states.len() - 1]) {
                    found.push(Near { edits, word: at as u32 });
                }
                at += 1;
                continue;
            }
            // The letter after these ruled the word out, and with it every
            // word that shares more than these.
            let alive = (states.len() - 1).min(255) as u8;
            at = next_sharing_at_most(&self.shared, at + 1, alive);
        }
        found
    }

    /// Calls `found` with every word that `automaton` accepts, in order, and
    /// where its documents are.
    pub(crate) fn each_accepted<A: Automaton, E>(
        &self,
        automaton: &A,
        mut found: impl FnMut(&[u8], &TermInfo) -> Result<(), E>,
    ) -> Result<(), E> {
        // The state after each letter of the current word.
        let mut states = vec![automaton.start()];
        let mut at = 0;
        while at < self.ends.len() {
            // See `matching`.
            states.truncate(usize::from(self.shared[at]) + 1);
            let word = self.bytes(at);
            let mut lost = false;
            for &byte in &word[states.len() - 1..] {
                let last = &states[states.len() - 1];
                if automaton.will_always_match(last) {
                    break;
                }
                let next = automaton.accept(last, byte);
                if !automaton.can_match(&next) {
                    lost = true;
                    break;
                }
                states.push(next);
            }
            let (followed, last) = (states.len() - 1, &states[states.len() - 1]);
            if lost {
                at = next_sharing_at_most(&self.shared, at + 1, followed.min(255) as u8);
                continue;
            }
            // What is certain after some letters is so for all words that
            // share them.
            let end = match (automaton.will_always_match(last), followed) {
                (true, 0) => self.ends.len(),
                (true, 1..=255) => next_sharing_at_most(&self.shared, at + 1, followed as u8 - 1),
                (true, _) => at + 1,
                (false, _) => at + usize::from(automaton.is_match(last)),
            };
            for word in at..end {
                found(self.bytes(word), &self.info(word))?;
            }
            at = end.max(at + 1);
        }
        Ok(())
    }
}

/// The first position from `at` on whose number is at most `most`, or the
/// end.
fn next_sharing_at_most(shared: &[u8], mut at: usize, most: u8) -> usize {
    // It is often close.
    let near = shared.get(at..).unwrap_or_default().iter().take(8);
    for (i, &shared) in near.enumerate() {
        if shared <= most {
            return at + i;
        }
    }
    at = (at + 8).min(shared.len());
    while let Some(block) = shared.get(at..at + 64) {
        // No early exit, so that the block is compared at once.
        if block.iter().fold(false, |any, &shared| any | (shared <= most)) {
            break;
        }
        at += 64;
    }
    let rest = shared.get(at..).unwrap_or_default();
    at + rest.iter().position(|&shared| shared <= most).unwrap_or(rest.len())
}

#[cfg(test)]
mod tests {
    use super::Words;
    use crate::fuzzy::edit_distance;
    use crate::query::automaton::{DEFAULT_STATES, Effort, near, prefix, wildcard};

    fn words(mut list: Vec<String>) -> Words {
        list.sort();
        list.dedup();
        let mut words = Words::default();
        for (i, word) in list.iter().enumerate() {
            words.push(word.as_bytes(), i as u32 + 1);
        }
        words.postings = (0..=list.len() as u32).collect();
        words.positions = words.postings.clone();
        words
    }

    fn some_words() -> (Vec<String>, impl FnMut(u64) -> String) {
        // A small xorshift: the same words every time.
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        let letters = ['a', 'b', '1', '2', '-', 'é', '漢'];
        let mut word = move |longest: u64| -> String {
            (0..random(longest) + 1).map(|_| letters[random(letters.len() as u64) as usize]).collect()
        };
        let mut list: Vec<String> = (0..3000).map(|_| word(8)).collect();
        // Longer than the shared length can say.
        list.extend((0..40).map(|_| format!("{}{}", "ab".repeat(140), word(4))));
        (list, word)
    }

    #[test]
    fn finds_all_that_match_a_pattern() {
        let (list, _) = some_words();
        let words = words(list.clone());
        let effort = || Effort::new(DEFAULT_STATES);
        let long = "ab".repeat(130);
        for matcher in [
            wildcard("*", false, &mut effort()),
            wildcard("a*b?*", false, &mut effort()),
            wildcard("*1-*", false, &mut effort()),
            wildcard("zz*", false, &mut effort()),
            prefix("", false, &mut effort()),
            prefix("b", false, &mut effort()),
            prefix("\u{e9}a", false, &mut effort()),
            prefix(&long, false, &mut effort()),
            near("ab12", 2, 0, true, &mut effort()).map(|near| near.of_beginnings(1, 5)),
        ] {
            let Ok(matcher) = matcher else { panic!("too much") };
            let mut found = Vec::new();
            let all = words.each_accepted(&matcher, |word, info| {
                found.push((
                    String::from_utf8_lossy(word).into_owned(),
                    info.doc_freq,
                    info.postings_range.start,
                ));
                Ok::<(), ()>(())
            });
            assert!(all.is_ok());
            let all = (0..words.ends.len()).map(|n| (words.text(n as u32).to_string(), n as u32 + 1, n));
            let expected: Vec<_> = all.filter(|(word, ..)| matcher.matches(word)).collect();
            assert_eq!(found, expected, "{}", matcher.text);
        }
    }

    /// Finds what comparing with every word finds.
    #[test]
    fn finds_every_neighbour() {
        let (list, mut word) = some_words();
        let words = words(list.clone());
        let typed: Vec<String> =
            (0..150).map(|_| word(9)).chain([list[3010].clone(), String::new()]).collect();
        for typed in typed {
            for edits in [0, 1, 2] {
                let found: Vec<(String, usize)> = words
                    .near(&typed, edits, usize::MAX)
                    .into_iter()
                    .map(|near| (words.text(near.word).to_string(), usize::from(near.edits)))
                    .collect();
                let expected: Vec<(String, usize)> = (0..words.ends.len() as u32)
                    .map(|word| words.text(word).to_string())
                    .map(|word| (word.clone(), edit_distance(&typed, &word)))
                    .filter(|(_, distance)| *distance <= usize::from(edits))
                    .collect();
                assert_eq!(found, expected, "near {typed:?} by {edits}");
            }
        }
    }
}
