//! The syntax of `query_string`, which is Lucene's classic one.

use serde_json::Value;
use tantivy::query::{Occur, Query};

use ruskdb_common::{Error, Problem, Result};

use super::super::options::{Fuzziness, failed_to_create, on_shard};
use super::lexer::{Failure, Kind, Token, tokens, unescape};
use super::{Asked, Made};

/// A text without the meaning its signs have.
pub(super) fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for letter in text.chars() {
        if r#"\+-!():^[]"{}~*?|&/"#.contains(letter) {
            out.push('\\');
        }
        out.push(letter);
    }
    out
}

/// What the text comes to: nothing, if it has no words.
pub(super) fn parse(text: &str, asked: &Asked<'_>) -> Result<Option<Made>> {
    let tokens = tokens(text).map_err(|failure| match failure {
        Failure::TooMany => super::super::too_many_clauses(),
        Failure::At(at) => {
            let column = text[..at].chars().count() + 1;
            unparsable(text, format!("Lexical error at line 1, column {column}."))
        }
    })?;
    Parser { text, tokens, next: 0, asked }.parse()
}

fn unparsable(text: &str, why: impl std::fmt::Display) -> Error {
    let cause = Problem::bad("parse_exception", format!("Cannot parse '{text}': {why}"));
    on_shard(Problem::bad("query_shard_exception", format!("Failed to parse query [{text}]")).because(cause))
}

/// What stands before a clause.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Join {
    None,
    And,
    Or,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sign {
    None,
    Required,
    Forbidden,
}

/// Clauses that are being read, inside of the same parentheses.
struct Group {
    /// The field the words are for, if they name none.
    field: Option<String>,
    clauses: Vec<(Occur, Made)>,
    beside: Vec<Box<dyn Query>>,
    started: bool,
    /// The first clause has no sign, so that alone it stands for the group.
    plain: bool,
    /// How the group joins the one it is in.
    join: Join,
    sign: Sign,
}

impl Group {
    fn new(field: Option<String>, join: Join, sign: Sign) -> Self {
        Self { field, clauses: Vec::new(), beside: Vec::new(), started: false, plain: false, join, sign }
    }

    fn start(&mut self, plain: bool) {
        self.plain |= plain && !self.started;
        self.started = true;
    }

    fn add(&mut self, join: Join, sign: Sign, made: Option<Made>, all: bool) {
        self.start(sign == Sign::None && made.is_some());
        if let Some((occur, _)) = self.clauses.last_mut().filter(|(occur, _)| *occur != Occur::MustNot) {
            match join {
                Join::And => *occur = Occur::Must,
                Join::Or if all => *occur = Occur::Should,
                _ => {}
            }
        }
        let Some(made) = made else { return };
        let required = match all {
            true => join != Join::Or,
            false => sign == Sign::Required || join == Join::And,
        };
        let occur = match (sign, required) {
            (Sign::Forbidden, _) => Occur::MustNot,
            (_, true) => Occur::Must,
            _ => Occur::Should,
        };
        self.clauses.push((occur, made));
    }

    fn finish(mut self) -> Result<Option<Made>> {
        match self.clauses.len() {
            0 => Ok(None),
            1 if self.plain => Ok(self.clauses.pop().map(|(_, made)| made)),
            _ => Made::several(self.clauses).map(|made| Some(made.with_beside(self.beside))),
        }
    }
}

struct Parser<'t> {
    text: &'t str,
    tokens: Vec<Token<'t>>,
    next: usize,
    asked: &'t Asked<'t>,
}

impl<'t> Parser<'t> {
    fn kind(&self, ahead: usize) -> Kind {
        self.tokens.get(self.next + ahead).map_or(Kind::End, |token| token.kind)
    }

    fn take(&mut self) -> Token<'t> {
        let token = self.tokens[self.next];
        self.next = (self.next + 1).min(self.tokens.len() - 1);
        token
    }

    fn take_if(&mut self, kind: Kind) -> Option<Token<'t>> {
        (self.kind(0) == kind).then(|| self.take())
    }

    fn unexpected(&self, token: Token<'_>) -> Error {
        let what = if token.kind == Kind::End { "<EOF>" } else { token.text };
        let column = self.text[..token.at].chars().count();
        unparsable(self.text, format!("Encountered \"{what}\" at line 1, column {column}."))
    }

    fn plain(&self, text: &str) -> Result<String> {
        unescape(text).map_err(|why| unparsable(self.text, why))
    }

    fn parse(mut self) -> Result<Option<Made>> {
        let all = self.asked.matching.conjunction;
        let mut group = Group::new(None, Join::None, Sign::None);
        // Those the group is in.
        let mut around: Vec<Group> = Vec::new();
        loop {
            if group.started && self.kind(0) == Kind::End && around.is_empty() {
                return group.finish();
            }
            if group.started
                && self.kind(0) == Kind::Close
                && let Some(outer) = around.pop()
            {
                self.take();
                let (join, sign) = (group.join, group.sign);
                let made = std::mem::replace(&mut group, outer).finish()?;
                let made = boosted(made, self.boost()?)?;
                group.add(join, sign, made, all);
                continue;
            }
            if self.kind(0) == Kind::Word && self.goes_on(1) {
                let words = self.words()?;
                let made = self.asked.text(group.field.as_deref(), &words)?;
                group.start(made.is_some());
                let occur = if all { Occur::Must } else { Occur::Should };
                match made {
                    Some(Made::Several { clauses, beside, boost: 1.0, .. }) => {
                        group.clauses.extend(clauses);
                        group.beside.extend(beside);
                    }
                    other => group.clauses.extend(other.map(|made| (occur, made))),
                }
                continue;
            }
            let join = match self.kind(0) {
                Kind::And if group.started => Join::And,
                Kind::Or if group.started => Join::Or,
                _ => Join::None,
            };
            if join != Join::None {
                self.take();
            }
            let sign = match self.kind(0) {
                Kind::Plus => Sign::Required,
                Kind::Minus | Kind::Not => Sign::Forbidden,
                _ => Sign::None,
            };
            if sign != Sign::None {
                self.take();
            }
            let mut field = group.field.clone();
            if matches!(self.kind(0), Kind::Word | Kind::Star) && self.kind(1) == Kind::Colon {
                let name = self.take().text;
                self.take();
                field = Some(self.plain(name)?);
            }
            if self.take_if(Kind::Open).is_some() {
                around.push(std::mem::replace(&mut group, Group::new(field, join, sign)));
                continue;
            }
            let made = self.term(field.as_deref())?;
            group.add(join, sign, made, all);
        }
    }

    /// Whether the token is a word that belongs to the ones before it: what
    /// comes after it is not only about this one.
    fn goes_on(&self, ahead: usize) -> bool {
        self.kind(ahead) == Kind::Word
            && !matches!(
                self.kind(ahead + 1),
                Kind::Colon | Kind::Star | Kind::Caret | Kind::Tilde | Kind::And | Kind::Or
            )
    }

    /// Words in a row are analyzed together.
    fn words(&mut self) -> Result<String> {
        let mut words = self.take().text.to_string();
        // Each on its own, so that a mistake in one is not made up for by
        // the blank after it.
        words = self.plain(&words)?;
        while self.goes_on(0) {
            let word = self.take().text;
            words.push(' ');
            words.push_str(&self.plain(word)?);
        }
        Ok(words)
    }

    fn boost(&mut self) -> Result<f32> {
        if self.take_if(Kind::Caret).is_none() {
            return Ok(1.0);
        }
        let number = self.take();
        if number.kind != Kind::Number {
            return Err(self.unexpected(number));
        }
        let boost: f32 = number.text.parse().unwrap_or(f32::INFINITY);
        match boost.is_finite() {
            true => Ok(boost),
            false => Err(failed_to_create("boost must be a positive float, got Infinity")),
        }
    }

    /// `~` and `^` after a term, in either order.
    fn suffix(&mut self) -> Result<(Option<&'t str>, f32)> {
        let before = self.take_if(Kind::Tilde);
        let boost = self.boost()?;
        let tilde = before.or_else(|| self.take_if(Kind::Tilde));
        Ok((tilde.map(|token| &token.text[1..]), boost))
    }

    fn term(&mut self, field: Option<&str>) -> Result<Option<Made>> {
        let token = self.take();
        let inner = || &token.text[1..token.text.len() - 1];
        let asked = self.asked;
        let (made, boost) = match token.kind {
            Kind::From(inclusive) => {
                let lower = self.bound()?;
                let to = self.take();
                if to.kind != Kind::To {
                    return Err(self.unexpected(to));
                }
                let upper = self.bound()?;
                let end = self.take();
                let Kind::Until(also) = end.kind else { return Err(self.unexpected(end)) };
                let boost = self.boost()?;
                let bound = |bound: Option<String>, inclusive| bound.map(|bound| (bound, inclusive));
                (asked.range(field, bound(lower, inclusive), bound(upper, also))?, boost)
            }
            Kind::Quoted => {
                let (tilde, boost) = self.suffix()?;
                let slop = match tilde.and_then(|slop| slop.parse::<f32>().ok()) {
                    Some(slop) => slop as i32,
                    None => asked.slop,
                };
                (asked.phrase(field, &self.plain(inner())?, slop)?, boost)
            }
            Kind::Word | Kind::Sign | Kind::Star | Kind::Beginning | Kind::Pattern | Kind::Expression => {
                let (tilde, boost) = self.suffix()?;
                let text = self.plain(token.text)?;
                let made = match (token.kind, tilde) {
                    (Kind::Star | Kind::Pattern, _) => self.pattern(field, token.text)?,
                    (Kind::Beginning, _) => {
                        let beginning = self.plain(&token.text[..token.text.len() - 1])?;
                        asked.beginning(field, &beginning)?
                    }
                    (Kind::Expression, _) => asked.expression(field, inner())?,
                    (_, Some(edits)) => asked.near(field, &text, self.fuzziness(edits)?)?,
                    (Kind::Sign, _) => asked.text(field, &text[..1])?,
                    _ => asked.text(field, &text)?,
                };
                (made, boost)
            }
            _ => return Err(self.unexpected(token)),
        };
        boosted(made, boost)
    }

    fn pattern(&self, field: Option<&str>, pattern: &str) -> Result<Option<Made>> {
        if !self.asked.leading_wildcard && pattern != "*" && pattern.starts_with(['*', '?']) {
            let why = "'*' or '?' not allowed as first character in WildcardQuery";
            return Err(unparsable(self.text, why));
        }
        self.asked.pattern(field, pattern)
    }

    /// One end of a range, if it has one.
    fn bound(&mut self) -> Result<Option<String>> {
        let token = self.take();
        match token.kind {
            Kind::Bound if token.text == "*" => Ok(None),
            Kind::Bound | Kind::To => self.plain(token.text).map(Some),
            Kind::QuotedBound => self.plain(&token.text[1..token.text.len() - 1]).map(Some),
            _ => Err(self.unexpected(token)),
        }
    }

    fn fuzziness(&self, edits: &str) -> Result<Fuzziness> {
        if edits.is_empty() {
            return Ok(self.asked.fuzziness);
        }
        if edits.parse::<f64>().is_ok_and(|edits| edits.fract() != 0.0) {
            return Err(failed_to_create(format!(
                "fuzziness needs to be one of 0.0, 1.0 or 2.0 but was {edits}"
            )));
        }
        Fuzziness::parse(Some(&Value::from(edits))).map_err(|error| match error {
            Error::Problem(problem) => failed_to_create(problem.reason),
            other => other,
        })
    }
}

fn boosted(made: Option<Made>, boost: f32) -> Result<Option<Made>> {
    Ok(made.map(|made| made.boosted(boost)))
}
