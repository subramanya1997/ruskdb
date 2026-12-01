//! Lets tantivy index text with an [`Analyzer`].

use tantivy::tokenizer::{Token as TantivyToken, TokenStream, Tokenizer};

use crate::Analyzer;

#[derive(Clone)]
pub struct TantivyAnalyzer(pub Analyzer);

pub struct Tokens {
    tokens: Vec<TantivyToken>,
    next: usize,
}

impl Tokenizer for TantivyAnalyzer {
    type TokenStream<'a> = Tokens;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Tokens {
        // Words only: phrases and prefixes of them are answered at query
        // time from the words and their positions.
        let tokens = self
            .0
            .words_for_index(text)
            .into_iter()
            .map(|token| TantivyToken {
                offset_from: token.start,
                offset_to: token.end,
                position: token.position,
                text: token.text,
                position_length: 1,
            })
            .collect();
        Tokens { tokens, next: 0 }
    }
}

impl TokenStream for Tokens {
    fn advance(&mut self) -> bool {
        self.next += 1;
        self.next <= self.tokens.len()
    }

    fn token(&self) -> &TantivyToken {
        &self.tokens[self.next - 1]
    }

    fn token_mut(&mut self) -> &mut TantivyToken {
        &mut self.tokens[self.next - 1]
    }
}
