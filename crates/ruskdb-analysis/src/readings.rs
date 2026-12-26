//! A text as the row of words it is searched by when what somebody types is
//! how such a row begins.

use std::collections::BTreeMap;

use ruskdb_common::{Problem, Result};

use crate::{Analyzer, Tokens};

/// Bytes that all readings of a text may have together.
const MOST_BYTES: usize = 1 << 20;

/// How the words of a text are put in a row.
#[derive(Debug, Clone, Copy)]
pub struct Row {
    /// What is written between two words that follow each other, if anything
    /// is.
    pub between: Option<char>,
    /// Whether it is written once more for each word that was taken out.
    pub gaps: bool,
    /// How many readings there may be.
    pub most: usize,
}

impl Analyzer {
    /// The rows of words that a text can be read as. There are several where
    /// the analyzer puts words next to each other, such as synonyms or parts
    /// of a word, and none if it leaves no word.
    pub fn readings(&self, text: &str, row: Row) -> Result<Vec<String>> {
        let mut tokens = self.finished(text)?;
        if !row.gaps {
            close_gaps(&mut tokens);
        }
        let Some(last) = tokens.list.iter().map(|token| token.position).max() else {
            return Ok(Vec::new());
        };
        let mut starting: BTreeMap<usize, Vec<(usize, &str)>> = BTreeMap::new();
        for token in &tokens.list {
            let words = starting.entry(token.position).or_default();
            words.push((token.position + token.length.max(1) as usize, &token.text));
        }
        // What has been read when a place is reached.
        let mut reached: BTreeMap<usize, Vec<String>> = BTreeMap::from([(0, vec![String::new()])]);
        let mut bytes = 0;
        for place in 0..=last {
            let Some(mut before) = reached.remove(&place) else { continue };
            if let (Some(between), true) = (row.between, place > 0) {
                before.iter_mut().for_each(|read| read.push(between));
            }
            let Some(words) = starting.get(&place) else {
                add(&mut reached, place + 1, before);
                continue;
            };
            for (end, word) in words {
                bytes += before.iter().map(|read| read.len() + word.len()).sum::<usize>();
                if before.len() > row.most || bytes > MOST_BYTES {
                    return Err(too_many(text));
                }
                add(&mut reached, *end, before.iter().map(|read| format!("{read}{word}")).collect());
            }
        }
        let mut readings: Vec<String> = reached.into_values().flatten().collect();
        if let (Some(between), true) = (row.between, row.gaps) {
            let gaps = between.to_string().repeat(tokens.end.saturating_sub(last + 1));
            readings.iter_mut().for_each(|read| read.push_str(&gaps));
        }
        // The character that ends a reading where it is kept.
        readings.iter_mut().for_each(|read| read.retain(|letter| letter != '\0'));
        readings.sort_unstable();
        readings.dedup();
        if readings.len() > row.most { Err(too_many(text)) } else { Ok(readings) }
    }
}

fn too_many(text: &str) -> ruskdb_common::Error {
    let shown: String = text.chars().take(50).collect();
    let reason =
        format!("the analyzer puts too many words next to each other to read [{shown}] in every way");
    Problem::bad("illegal_argument_exception", reason).into()
}

fn add(reached: &mut BTreeMap<usize, Vec<String>>, place: usize, more: Vec<String>) {
    let known = reached.entry(place).or_default();
    known.extend(more);
    known.sort_unstable();
    known.dedup();
}

/// Moves the words together where some were taken out.
fn close_gaps(tokens: &mut Tokens) {
    let (mut before, mut place) = (None, 0);
    for token in &mut tokens.list {
        if before.is_some_and(|before| before != token.position) {
            place += 1;
        }
        before = Some(token.position);
        token.position = place;
    }
    tokens.end = place + 1;
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Registry;

    /// What Elasticsearch 9.6 suggests for how these begin tells the rows it
    /// has made of them.
    #[test]
    fn rows_have_every_word_and_every_gap() {
        let analysis = json!({
            "filter": {
                "few": { "type": "stop", "stopwords": ["the", "of"] },
                "same": { "type": "synonym_graph", "synonyms": ["ny, new york", "tv => television set, tv"] },
                "begun": { "type": "edge_ngram", "min_gram": 1, "max_gram": 3 },
            },
            "analyzer": {
                "few": { "tokenizer": "standard", "filter": ["lowercase", "few"] },
                "same": { "tokenizer": "standard", "filter": ["lowercase", "same"] },
                "begun": { "tokenizer": "standard", "filter": ["begun"] },
                "parts": { "tokenizer": "whitespace", "filter": ["word_delimiter_graph", "lowercase"] },
            },
        });
        let registry = Registry::new(&serde_json::from_value(analysis).unwrap()).unwrap();
        let row = Row { between: Some('_'), gaps: true, most: 20 };
        let read = |name: &str, text: &str, row: Row| registry.analyzer(name).unwrap().readings(text, row);
        for (name, text, rows) in [
            ("simple", "", vec![]),
            ("simple", " 12 ", vec![]),
            ("simple", "The  Beat-les 12", vec!["the_beat_les"]),
            ("keyword", "Beat the ", vec!["Beat the "]),
            ("few", "the of", vec![]),
            ("few", "the of beat", vec!["__beat"]),
            ("few", "beat the drum", vec!["beat__drum"]),
            ("few", "drum of the", vec!["drum__"]),
            ("same", "the ny marathon", vec!["the_new_york_marathon", "the_ny_marathon"]),
            ("same", "a tv", vec!["a_television_set", "a_tv"]),
            ("begun", "ab c", vec!["a_c", "ab_c"]),
            ("parts", "Wi-fi x", vec!["wi_fi_x"]),
        ] {
            assert_eq!(read(name, text, row).unwrap(), rows, "{text}");
        }
        let close = |text| read("few", text, Row { gaps: false, ..row }).unwrap();
        assert_eq!(
            (close("the of beat"), close("beat the drum")),
            (vec!["beat".into()], vec!["beat_drum".into()])
        );
        assert_eq!(close("drum of the"), ["drum"]);
        assert_eq!(read("few", "beat the drum", Row { between: None, ..row }).unwrap(), ["beatdrum"]);

        let error = read("begun", "abc abc abc", row).unwrap_err().to_string();
        assert!(error.contains("to read [abc abc abc] in every way"), "{error}");
        assert!(read("begun", &"abc ".repeat(5000), row).is_err());
    }
}
