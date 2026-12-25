//! Lets tantivy index text with an [`Analyzer`].

use tantivy::tokenizer::{Token as TantivyToken, TokenStream, Tokenizer};

use crate::Analyzer;

#[derive(Debug, Clone)]
pub struct TantivyAnalyzer {
    pub analyzer: Analyzer,
    /// How many places the last word of a value takes up. The values of an
    /// array are indexed one after the other, and with one place a phrase
    /// may begin in one of them and end in the next.
    pub last_word: usize,
}

pub struct Tokens {
    tokens: Vec<TantivyToken>,
    next: usize,
}

impl TantivyAnalyzer {
    /// What is indexed of `text`: words only. Phrases and prefixes of them are
    /// answered at query time from the words and their positions.
    pub fn tokens(&self, text: &str) -> Vec<TantivyToken> {
        let mut tokens: Vec<TantivyToken> = self
            .analyzer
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
        if let Some(last) = tokens.last_mut() {
            last.position_length = self.last_word;
        }
        tokens
    }
}

impl Tokenizer for TantivyAnalyzer {
    type TokenStream<'a> = Tokens;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Tokens {
        Tokens { tokens: self.tokens(text), next: 0 }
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
