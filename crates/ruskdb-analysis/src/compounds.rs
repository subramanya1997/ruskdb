//! Finds words of a dictionary inside compound words.

use ruskdb_common::Result;

use crate::filters::WordSet;
use crate::options::Options;
use crate::unicode::utf16_len;
use crate::{Token, bad};

pub(crate) struct Compounds {
    words: WordSet,
    /// Shorter words are not looked at.
    least: usize,
    /// How long the parts may be.
    min: usize,
    max: usize,
}

impl Compounds {
    pub(crate) fn build(name: &str, options: &Options) -> Result<Self> {
        let words = options.list("word_list").ok_or_else(|| {
            bad(format!("word_list must be provided for [{name}], either as a path to a file, or directly"))
        })?;
        let size = |key: &str, field: &str, default: i64| match options.number(key, default)? {
            ..0 => Err(bad(format!("{field} cannot be negative"))),
            size => Ok(size as usize),
        };
        Ok(Self {
            words: WordSet::new(words, false),
            least: size("min_word_size", "minWordSize", 5)?,
            min: size("min_subword_size", "minSubwordSize", 2)?,
            max: size("max_subword_size", "maxSubwordSize", 15)?,
        })
    }

    /// Adds the longest part at each place, and goes on after it. The
    /// options that ask for this change nothing: Elasticsearch does it
    /// without them too.
    pub(crate) fn split(&self, token: Token, out: &mut Vec<Token>) {
        let text = token.text.clone();
        let bounds: Vec<usize> = text.char_indices().map(|(at, _)| at).chain([text.len()]).collect();
        let (whole, length) = (utf16_len(&text), bounds.len() - 1);
        out.push(token);
        if whole < self.least {
            return;
        }
        let token = out[out.len() - 1].clone();
        let mut at = 0;
        while at + self.min.max(1) <= length {
            let sizes = (self.min.max(1)..=self.max.min(length - at)).rev();
            let part = |size: usize| &text[bounds[at]..bounds[at + size]];
            match sizes.clone().find(|size| self.words.contains(part(*size))) {
                Some(size) => {
                    out.push(token.with_text(part(size)));
                    at += size;
                }
                None => at += 1,
            }
        }
    }
}
