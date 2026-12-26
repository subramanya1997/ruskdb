//! What the terms of a field of suggestions are made of.
//!
//! ```text
//! [ context: its number, its value, 0 ]     only in a field with contexts
//! [ the row of words it is searched by, 0 ]
//! [ weight: u32 BE, all bits turned over ]
//! [ the text as it was given ]
//! ```
//!
//! So all that begin the same way lie together. Among those with the same
//! words the heaviest is first, and of the same weight they are in the order
//! of their texts.

use ruskdb_common::{Error, Result};

/// The end of a value and of a row of words, neither of which has it inside.
const END: u8 = 0;

/// A suggestion as one term.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Key<'a> {
    /// The place of a context in the mapping, and its value.
    pub context: Option<(u8, &'a [u8])>,
    /// The row of words.
    pub row: &'a [u8],
    pub weight: u32,
    pub text: &'a str,
}

/// How all terms begin that belong to a value of a context.
pub fn context_prefix(place: u8, value: &[u8]) -> Vec<u8> {
    let mut start = Vec::with_capacity(value.len() + 2);
    start.push(place);
    start.extend(value);
    start.push(END);
    start
}

impl<'a> Key<'a> {
    pub fn to_bytes(self) -> Vec<u8> {
        let mut out = self.context.map(|(place, value)| context_prefix(place, value)).unwrap_or_default();
        out.reserve(self.row.len() + self.text.len() + 5);
        out.extend(self.row);
        out.push(END);
        out.extend((!self.weight).to_be_bytes());
        out.extend(self.text.as_bytes());
        out
    }

    /// Takes a term apart.
    pub fn read(term: &'a [u8], has_contexts: bool) -> Result<Self> {
        Self::parse(term, has_contexts).ok_or_else(|| Error::Index("corrupt term of a suggestion".into()))
    }

    fn parse(term: &'a [u8], has_contexts: bool) -> Option<Self> {
        let cut = |bytes: &'a [u8]| {
            let end = bytes.iter().position(|byte| *byte == END)?;
            Some((&bytes[..end], &bytes[end + 1..]))
        };
        let (context, rest) = match has_contexts {
            true => {
                let (value, rest) = cut(term.get(1..)?)?;
                (Some((term[0], value)), rest)
            }
            false => (None, term),
        };
        let (row, rest) = cut(rest)?;
        let (weight, text) = rest.split_first_chunk::<4>()?;
        Some(Self {
            context,
            row,
            weight: !u32::from_be_bytes(*weight),
            text: std::str::from_utf8(text).ok()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_are_in_the_order_they_are_suggested_in() {
        let key = |row: &'static str, weight, text| Key { context: None, row: row.as_bytes(), weight, text };
        let keys = [
            key("beat", u32::MAX, "Beat"),
            key("beat", 7, "beat"),
            key("beat", 1, "Beat"),
            key("beat", 1, "beat"),
            key("beat", 0, ""),
            key("beat\u{1f}it", 9, "Beat it"),
            key("beatles", 9, "beatles"),
        ];
        let terms: Vec<Vec<u8>> = keys.into_iter().map(Key::to_bytes).collect();
        assert!(terms.is_sorted());
        for (term, key) in terms.iter().zip(keys) {
            assert_eq!(Key::read(term, false).unwrap(), key);
        }

        let within = |value: &'static str| Key { context: Some((2, value.as_bytes())), ..keys[1] };
        let terms: Vec<Vec<u8>> = ["", "x", "xy"].map(|value| within(value).to_bytes()).to_vec();
        assert!(terms.is_sorted());
        assert_eq!(Key::read(&terms[1], true).unwrap(), within("x"));
        assert!(
            terms[1].starts_with(&context_prefix(2, b"x")) && !terms[2].starts_with(&context_prefix(2, b"x"))
        );
        for broken in [&b""[..], b"beat", b"beat\0abc", b"\x02x", b"beat\0abcd\xff"] {
            assert!(Key::read(broken, false).is_err());
        }
    }
}
