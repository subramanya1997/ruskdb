//! Lets tantivy index text with an [`Analyzer`].

use tantivy::tokenizer::{Token as TantivyToken, TokenStream, Tokenizer};

use crate::{Analyzer, Token};

#[derive(Debug, Clone)]
pub struct TantivyAnalyzer {
    pub analyzer: Analyzer,
    /// The places between two values of an array, which are indexed one after
    /// the other. Without any a phrase may begin in one of them and end in
    /// the next, and words dropped at the end of a value do not count.
    pub gap: Option<usize>,
}

pub struct Tokens {
    tokens: Vec<TantivyToken>,
    next: usize,
}

impl TantivyAnalyzer {
    /// What is indexed of `text`: words only. Phrases and prefixes of them are
    /// answered at query time from the words and their positions.
    pub fn tokens(&self, text: &str) -> Vec<TantivyToken> {
        let (words, end) = self.analyzer.words_and_end(text);
        let word = |token: Token| TantivyToken {
            offset_from: token.start,
            offset_to: token.end,
            position: token.position,
            text: token.text,
            position_length: 1,
        };
        let mut tokens: Vec<TantivyToken> = words.into_iter().map(word).collect();
        if let (Some(last), Some(gap)) = (tokens.last_mut(), self.gap) {
            // One more is left by tantivy.
            last.position_length = end.saturating_sub(last.position + 1) + gap;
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
