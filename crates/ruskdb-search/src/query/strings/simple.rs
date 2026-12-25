//! The syntax of `simple_query_string`. Nothing in it is an error: a sign
//! that makes no sense where it stands is a letter or left out.

use serde_json::Value;
use tantivy::query::{AllQuery, Occur};

use ruskdb_common::Result;

use super::super::constant::everything_scored;
use super::super::options::{Fuzziness, illegal, scalar_text};
use super::{Asked, Made};

/// Which signs mean something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Signs(u32);

impl Signs {
    const AND: Self = Self(1);
    const NOT: Self = Self(1 << 1);
    const OR: Self = Self(1 << 2);
    const PREFIX: Self = Self(1 << 3);
    const PHRASE: Self = Self(1 << 4);
    const PRECEDENCE: Self = Self(1 << 5);
    const ESCAPE: Self = Self(1 << 6);
    const WHITESPACE: Self = Self(1 << 7);
    const FUZZY: Self = Self(1 << 8);
    const NEAR: Self = Self(1 << 9);

    /// A number, or names with `|` between them.
    pub fn parse(value: Option<&Value>) -> Result<Self> {
        let Some(value) = value else { return Ok(Self(u32::MAX)) };
        if let Some(bits) = value.as_i64() {
            return Ok(Self(bits as u32));
        }
        let text = scalar_text(value)?;
        if text.is_empty() {
            return Ok(Self(u32::MAX));
        }
        let mut signs = Self(0);
        for name in text.split('|').filter(|name| !name.is_empty()) {
            let sign = match name.to_ascii_uppercase().as_str() {
                "ALL" => Self(u32::MAX),
                "NONE" => Self(0),
                "AND" => Self::AND,
                "NOT" => Self::NOT,
                "OR" => Self::OR,
                "PREFIX" => Self::PREFIX,
                "PHRASE" => Self::PHRASE,
                "PRECEDENCE" => Self::PRECEDENCE,
                "ESCAPE" => Self::ESCAPE,
                "WHITESPACE" => Self::WHITESPACE,
                "FUZZY" => Self::FUZZY,
                "NEAR" | "SLOP" => Self::NEAR,
                _ => return Err(illegal(format!("Unknown simple_query_string flag [{name}]"))),
            };
            // Either of these is about all signs.
            if matches!(sign, Self(0 | u32::MAX)) {
                return Ok(sign);
            }
            signs.0 |= sign.0;
        }
        Ok(signs)
    }

    fn has(self, sign: Self) -> bool {
        self.0 & sign.0 != 0
    }
}

/// What the text comes to: nothing, if it has no words.
pub(super) fn parse(text: &str, signs: Signs, asked: &Asked<'_>) -> Result<Option<Made>> {
    let letters: Vec<char> = text.chars().collect();
    let closing = if signs.has(Signs::PRECEDENCE) { closing(&letters, signs) } else { Vec::new() };
    Reader { letters: &letters, signs, at: 0 }.read(&closing, asked)
}

/// For each opening parenthesis where it is closed, if it is.
fn closing(letters: &[char], signs: Signs) -> Vec<Option<usize>> {
    let mut closing = vec![None; letters.len()];
    let mut open = Vec::new();
    let mut at = 0;
    while let Some(letter) = letters.get(at) {
        match letter {
            '\\' if signs.has(Signs::ESCAPE) => at += 1,
            '(' => open.push(at),
            ')' => {
                if let Some(from) = open.pop() {
                    closing[from] = Some(at);
                }
            }
            _ => {}
        }
        at += 1;
    }
    closing
}

/// The clauses of a group so far. They are joined from left to right: a
/// sign other than the one before makes one clause of all there are.
struct Group {
    made: Option<Made>,
    /// The sign that is to join the next clause, and the one before it.
    next: Option<Occur>,
    before: Option<Occur>,
    /// Where the group ends, and whether it is negated.
    end: usize,
    negated: bool,
}

impl Group {
    fn new(end: usize, negated: bool) -> Self {
        Self { made: None, next: None, before: None, end, negated }
    }

    fn join(&mut self, sign: Occur) {
        if self.made.is_some() {
            self.next.get_or_insert(sign);
        }
    }

    fn add(&mut self, made: Option<Made>, negated: bool, usual: Occur) -> Result<()> {
        let Some(mut made) = made else { return Ok(()) };
        if negated {
            let all = Made::One(everything_scored(Box::new(AllQuery)));
            made = Made::several(vec![(Occur::MustNot, made), (Occur::Should, all)])?;
        }
        let Some(all) = self.made.take() else {
            self.made = Some(made);
            self.next = None;
            return Ok(());
        };
        let sign = self.next.take().unwrap_or(usual);
        self.made = Some(match self.before.replace(sign) == Some(sign) {
            true => all.and(sign, made)?,
            false => Made::several(vec![(sign, all), (sign, made)])?,
        });
        Ok(())
    }
}

struct Reader<'t> {
    letters: &'t [char],
    signs: Signs,
    at: usize,
}

impl Reader<'_> {
    fn read(mut self, closing: &[Option<usize>], asked: &Asked<'_>) -> Result<Option<Made>> {
        let usual = asked.usual();
        let mut group = Group::new(self.letters.len(), false);
        let mut around: Vec<Group> = Vec::new();
        let mut negated = false;
        loop {
            if self.at >= group.end {
                let Some(outer) = around.pop() else { return Ok(group.made) };
                let inner = std::mem::replace(&mut group, outer);
                group.add(inner.made, inner.negated, usual)?;
                self.at = inner.end + 1;
                continue;
            }
            let was_negated = std::mem::take(&mut negated);
            match self.letters[self.at] {
                '(' if self.signs.has(Signs::PRECEDENCE) => {
                    self.at += 1;
                    match closing[self.at - 1] {
                        // One that is never closed is left out.
                        None => {}
                        Some(end) if end == self.at => {
                            group.next = None;
                            self.at += 1;
                        }
                        Some(end) => around.push(std::mem::replace(&mut group, Group::new(end, was_negated))),
                    }
                }
                ')' if self.signs.has(Signs::PRECEDENCE) => self.at += 1,
                '"' if self.signs.has(Signs::PHRASE) => {
                    self.at += 1;
                    match self.phrase(group.end) {
                        None => {}
                        Some((text, _)) if text.is_empty() && self.letters[self.at - 1] == '"' => {
                            group.next = None;
                        }
                        Some((text, slop)) => {
                            group.add(asked.phrase(None, &text, slop)?, was_negated, usual)?;
                        }
                    }
                }
                '+' if self.signs.has(Signs::AND) => {
                    group.join(Occur::Must);
                    self.at += 1;
                }
                '|' if self.signs.has(Signs::OR) => {
                    group.join(Occur::Should);
                    self.at += 1;
                }
                '-' if self.signs.has(Signs::NOT) => {
                    negated = !was_negated;
                    self.at += 1;
                }
                ' ' | '\t' | '\n' | '\r' if self.signs.has(Signs::WHITESPACE) => self.at += 1,
                _ => {
                    let made = match self.token(group.end) {
                        Token::Nothing => None,
                        Token::Word(text) => asked.text(None, &text)?,
                        Token::Beginning(text) => asked.beginning(None, &text)?,
                        Token::Near(text, edits) => asked.near(None, &text, Fuzziness::Fixed(edits))?,
                    };
                    group.add(made, was_negated, usual)?;
                }
            }
        }
    }

    /// Whether a word ends here.
    fn ends_word(&self) -> bool {
        match self.letters[self.at] {
            '"' => self.signs.has(Signs::PHRASE),
            '|' => self.signs.has(Signs::OR),
            '+' => self.signs.has(Signs::AND),
            '(' | ')' => self.signs.has(Signs::PRECEDENCE),
            ' ' | '\t' | '\n' | '\r' => self.signs.has(Signs::WHITESPACE),
            _ => false,
        }
    }

    /// The rest of a phrase and its slop. None, without going on, if it
    /// does not end.
    fn phrase(&mut self, end: usize) -> Option<(String, i32)> {
        let start = self.at;
        let mut text = String::new();
        while self.at < end {
            match self.letters[self.at] {
                '\\' if self.signs.has(Signs::ESCAPE) => {
                    self.at += 1;
                    text.extend(self.letters[..end].get(self.at));
                    self.at += 1;
                }
                '"' => {
                    self.at += 1;
                    let loose = self.signs.has(Signs::NEAR) && self.letters[..end].get(self.at) == Some(&'~');
                    let slop = if loose { self.after_tilde(end) } else { 0 };
                    return Some((text, slop));
                }
                letter => {
                    text.push(letter);
                    self.at += 1;
                }
            }
        }
        self.at = start;
        None
    }

    /// The number after the `~` this is at, two if there is none.
    fn number(&mut self, end: usize) -> i32 {
        self.at += 1;
        let start = self.at;
        while self.at < end && !self.ends_word() {
            self.at += 1;
        }
        let digits: String = self.letters[start..self.at].iter().collect();
        if digits.is_empty() { 2 } else { digits.parse::<i32>().unwrap_or(0).max(0) }
    }

    /// The slop of a phrase. The letter that ends it is left out.
    fn after_tilde(&mut self, end: usize) -> i32 {
        let is_last = self.at + 1 == end;
        let slop = self.number(end);
        self.at = (self.at + 1).min(end);
        if is_last { 0 } else { slop }
    }

    fn token(&mut self, end: usize) -> Token {
        let mut text = String::new();
        let mut begins = false;
        while self.at < end {
            match self.letters[self.at] {
                '\\' if self.signs.has(Signs::ESCAPE) => {
                    begins = false;
                    self.at += 1;
                    text.extend(self.letters[..end].get(self.at));
                    self.at += 1;
                    continue;
                }
                _ if self.ends_word() => break,
                '~' if !text.is_empty() && self.signs.has(Signs::FUZZY) => {
                    return match self.number(end) {
                        0 => Token::Word(text),
                        edits => Token::Near(text, edits.min(2) as u8),
                    };
                }
                letter => {
                    begins = letter == '*' && !text.is_empty() && self.signs.has(Signs::PREFIX);
                    text.push(letter);
                }
            }
            self.at += 1;
        }
        match text {
            text if text.is_empty() => Token::Nothing,
            mut text if begins => {
                text.pop();
                Token::Beginning(text)
            }
            text => Token::Word(text),
        }
    }
}

enum Token {
    Nothing,
    Word(String),
    Beginning(String),
    Near(String, u8),
}
