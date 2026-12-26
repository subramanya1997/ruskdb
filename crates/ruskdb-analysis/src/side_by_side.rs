//! What the sub-fields of a `search_as_you_type` field have for words. An
//! index does without them, but `_analyze` shows them.

use std::collections::BTreeMap;

use ruskdb_common::Part;

use crate::{Kind, Token, Tokens};

/// The most letters that a beginning of such words has.
pub const LONGEST_BEGINNING: usize = 20;
/// Ways through the words of one text that are looked at.
const MAX_WAYS: usize = 1 << 21;

/// Some words that follow each other.
struct Way {
    text: String,
    words: usize,
    /// The place after the last of them, and where that ends in the text.
    next: usize,
    end: usize,
}

/// The words side by side that `part` makes of the tokens of its field, but
/// not many more than `most`. A word that was dropped leaves an empty one,
/// unless it is the first.
pub(crate) fn of(part: Part, tokens: Tokens, most: usize) -> Tokens {
    let (size, are_cut) = match part {
        Part::Shingles(size) => (size, false),
        Part::Beginnings(size) => (size, true),
    };
    // Beginnings also go on after the last word.
    let places = tokens.end + if are_cut { size.saturating_sub(1) } else { 0 };
    let mut at_place: BTreeMap<usize, Vec<&Token>> = BTreeMap::new();
    for token in &tokens.list {
        at_place.entry(token.position).or_default().push(token);
    }
    let mut list = Vec::new();
    let mut looked_at = 0;
    for first in &tokens.list {
        let next = first.position + first.length as usize;
        let mut ways = vec![Way { text: first.text.clone(), words: 1, next, end: first.end }];
        while let Some(way) = ways.pop() {
            looked_at += 1;
            if list.len() > most || looked_at > MAX_WAYS {
                break;
            }
            let missing = size - way.words;
            if missing == 0 {
                let whole =
                    Token { end: way.end, length: 1, kind: Kind::Shingle, ..first.with_text(way.text) };
                match are_cut {
                    true => list.extend(beginnings(&whole)),
                    false => list.push(whole),
                }
            } else if let Some(followers) = at_place.get(&way.next) {
                // The last one pushed is looked at first.
                ways.extend(followers.iter().rev().map(|token| Way {
                    text: format!("{} {}", way.text, token.text),
                    words: way.words + 1,
                    next: way.next + token.length as usize,
                    end: way.end.max(token.end),
                }));
            } else if way.next + missing <= places {
                ways.push(Way {
                    text: way.text + " ",
                    words: way.words + 1,
                    next: way.next + 1,
                    end: way.end,
                });
            }
        }
    }
    Tokens { list, ..tokens }
}

fn beginnings(whole: &Token) -> impl Iterator<Item = Token> + '_ {
    let ends = whole.text.char_indices().map(|(at, letter)| at + letter.len_utf8());
    ends.take(LONGEST_BEGINNING).map(|end| whole.with_text(&whole.text[..end]))
}
