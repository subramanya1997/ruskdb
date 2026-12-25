//! The scripts of `condition` and `predicate_token_filter`: a test on one
//! token, written in a small part of Painless. One expression is supported,
//! with the properties of `token`, strings, numbers and the usual operators.
//! Anything else is refused when the filter is built.

use ruskdb_common::Result;
use serde_json::Value;

use crate::options::Options;
use crate::{Token, bad, unicode};

/// What an expression can see.
struct Input<'a> {
    token: &'a Token,
    /// See `Tokens::offsets`.
    offsets: &'a [usize],
    /// Position of the token before, if there is one.
    previous: Option<usize>,
}

type Eval<T> = Box<dyn Fn(&Input<'_>) -> T + Send + Sync>;

/// An expression, by the type of its value.
enum Expression {
    Bool(Eval<bool>),
    Number(Eval<i64>),
    Text(Eval<String>),
    /// `token.term`, which is not a string to Painless: it never equals one.
    Term,
    /// `token` itself, of which only the properties are of use.
    Token,
}

use Expression::*;

pub(crate) struct Script {
    test: Eval<bool>,
    /// Whether it needs `Tokens::offsets`.
    pub(crate) reads_offsets: bool,
}

impl Script {
    pub(crate) fn build(name: &str, options: &Options<'_>) -> Result<Self> {
        let missing = || bad("must specify either [source] for an inline script or [id] for a stored script");
        let script = options.value("script").and_then(Value::as_object).ok_or_else(missing)?;
        if script.contains_key("id") {
            return Err(bad(format!("Cannot use stored scripts in tokenfilter [{name}]")));
        }
        let source = script.get("source").and_then(Value::as_str).ok_or_else(missing)?;
        if let Some(lang) = script.get("lang").and_then(Value::as_str).filter(|lang| *lang != "painless") {
            return Err(bad(format!("script_lang not supported [{lang}]")));
        }
        let refused = |why: String| {
            bad(format!(
                "cannot compile script [{source}] of tokenfilter [{name}]: {why}. Only one expression on the \
                 properties of [token] is supported"
            ))
        };
        let rest = lex(source).map_err(refused)?;
        let reads_offsets = rest.iter().any(|word| word.to_lowercase().ends_with("offset"));
        let mut parser = Parser { rest, at: 0 };
        parser.eat("return");
        let expression = parser.expression().map_err(refused)?;
        parser.eat(";");
        match (expression, parser.peek()) {
            (_, Some(other)) => Err(refused(format!("unexpected [{other}]"))),
            (Bool(test), None) => Ok(Self { test, reads_offsets }),
            _ => Err(refused("it does not give true or false".into())),
        }
    }

    pub(crate) fn test(&self, token: &Token, offsets: &[usize], previous: Option<usize>) -> bool {
        (self.test)(&Input { token, offsets, previous })
    }
}

/// Cuts a script into names, numbers, strings (with their first quote) and
/// operators.
fn lex(source: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut chars = source.chars().peekable();
    while let Some(c) = chars.next() {
        let mut word = String::from(c);
        match c {
            _ if c.is_whitespace() => continue,
            '\'' | '"' => loop {
                match chars.next() {
                    None => return Err("a string is not closed".into()),
                    Some(end) if end == c => break,
                    Some('\\') => word.extend(chars.next()),
                    Some(other) => word.push(other),
                }
            },
            _ if c.is_alphanumeric() || c == '_' => {
                while let Some(next) = chars.next_if(|c| c.is_alphanumeric() || *c == '_') {
                    word.push(next);
                }
            }
            '=' | '!' | '<' | '>' => word.extend(chars.next_if_eq(&'=')),
            '&' | '|' => word.extend(chars.next_if_eq(&c)),
            _ => {}
        }
        out.push(word);
    }
    Ok(out)
}

struct Parser {
    rest: Vec<String>,
    at: usize,
}

type Parsed = Result<Expression, String>;

impl Parser {
    fn peek(&self) -> Option<&str> {
        self.rest.get(self.at).map(String::as_str)
    }

    fn eat(&mut self, word: &str) -> bool {
        let found = self.peek() == Some(word);
        self.at += usize::from(found);
        found
    }

    fn expect(&mut self, word: &str) -> Result<(), String> {
        match self.eat(word) {
            true => Ok(()),
            false => Err(format!("expected [{word}] but found [{}]", self.peek().unwrap_or("end of script"))),
        }
    }

    fn expression(&mut self) -> Parsed {
        let mut left = self.all()?;
        while self.eat("||") {
            let (a, b) = both_flags("||", left, self.all()?)?;
            left = Bool(Box::new(move |input| a(input) || b(input)));
        }
        Ok(left)
    }

    fn all(&mut self) -> Parsed {
        let mut left = self.equality()?;
        while self.eat("&&") {
            let (a, b) = both_flags("&&", left, self.equality()?)?;
            left = Bool(Box::new(move |input| a(input) && b(input)));
        }
        Ok(left)
    }

    fn equality(&mut self) -> Parsed {
        let mut left = self.comparison()?;
        loop {
            let negate = match self.peek() {
                Some("==") => false,
                Some("!=") => true,
                _ => return Ok(left),
            };
            self.at += 1;
            let equal = equal(left, self.comparison()?)?;
            left = Bool(Box::new(move |input| equal(input) != negate));
        }
    }

    fn comparison(&mut self) -> Parsed {
        let left = self.sum()?;
        let compare: fn(&i64, &i64) -> bool = match self.peek() {
            Some("<") => i64::lt,
            Some("<=") => i64::le,
            Some(">") => i64::gt,
            Some(">=") => i64::ge,
            _ => return Ok(left),
        };
        self.at += 1;
        match (left, self.sum()?) {
            (Number(a), Number(b)) => Ok(Bool(Box::new(move |input| compare(&a(input), &b(input))))),
            _ => Err("only numbers can be compared".into()),
        }
    }

    fn sum(&mut self) -> Parsed {
        let mut left = self.product()?;
        loop {
            let add: fn(i64, i64) -> i64 = match self.peek() {
                Some("+") => i64::wrapping_add,
                Some("-") => i64::wrapping_sub,
                _ => return Ok(left),
            };
            self.at += 1;
            left = arithmetic(left, self.product()?, add)?;
        }
    }

    fn product(&mut self) -> Parsed {
        let mut left = self.value()?;
        loop {
            // Dividing by zero would end a script; here it gives zero.
            let multiply: fn(i64, i64) -> i64 = match self.peek() {
                Some("*") => i64::wrapping_mul,
                Some("/") => |a, b| a.checked_div(b).unwrap_or(0),
                Some("%") => |a, b| a.checked_rem(b).unwrap_or(0),
                _ => return Ok(left),
            };
            self.at += 1;
            left = arithmetic(left, self.value()?, multiply)?;
        }
    }

    fn value(&mut self) -> Parsed {
        if self.eat("!") {
            return match self.value()? {
                Bool(test) => Ok(Bool(Box::new(move |input| !test(input)))),
                _ => Err("[!] needs true or false".into()),
            };
        }
        if self.eat("-") {
            return arithmetic(Number(Box::new(|_| 0)), self.value()?, i64::wrapping_sub);
        }
        let mut value = self.primary()?;
        while self.eat(".") {
            let name = self.peek().unwrap_or_default().to_string();
            self.at += 1;
            let mut arguments = None;
            if self.eat("(") {
                let list = arguments.insert(Vec::new());
                while !self.eat(")") {
                    if !list.is_empty() {
                        self.expect(",")?;
                    }
                    list.push(self.expression()?);
                }
            }
            value = match (value, arguments) {
                (Token, None) => property(&name)?,
                (Token, Some(list)) if list.is_empty() => getter(&name)?,
                (Term, Some(list)) => term_method(&name, list)?,
                (Text(text), Some(list)) => method(text, &name, list)?,
                _ => return Err(format!("[{name}] is not known here")),
            };
        }
        Ok(value)
    }

    fn primary(&mut self) -> Parsed {
        let word = self.peek().ok_or("it ends too early")?.to_string();
        self.at += 1;
        match word.as_str() {
            "true" => Ok(Bool(Box::new(|_| true))),
            "false" => Ok(Bool(Box::new(|_| false))),
            "token" => Ok(Token),
            "(" => {
                let inner = self.expression()?;
                self.expect(")")?;
                Ok(inner)
            }
            _ => {
                if let Some(text) = word.strip_prefix(['\'', '"']).map(str::to_string) {
                    return Ok(Text(Box::new(move |_| text.clone())));
                }
                // A dot after a number makes it one with a fraction.
                match word.parse::<i64>() {
                    Ok(number) if self.peek() != Some(".") => Ok(Number(Box::new(move |_| number))),
                    _ => Err(format!("[{word}] is not supported")),
                }
            }
        }
    }
}

fn both_flags(operator: &str, a: Expression, b: Expression) -> Result<(Eval<bool>, Eval<bool>), String> {
    match (a, b) {
        (Bool(a), Bool(b)) => Ok((a, b)),
        _ => Err(format!("[{operator}] needs true or false on both sides")),
    }
}

fn arithmetic(a: Expression, b: Expression, combine: fn(i64, i64) -> i64) -> Parsed {
    match (a, b) {
        (Number(a), Number(b)) => Ok(Number(Box::new(move |input| combine(a(input), b(input))))),
        _ => Err("only numbers can be added or multiplied".into()),
    }
}

fn equal(a: Expression, b: Expression) -> Result<Eval<bool>, String> {
    Ok(match (a, b) {
        (Bool(a), Bool(b)) => Box::new(move |input| a(input) == b(input)),
        (Number(a), Number(b)) => Box::new(move |input| a(input) == b(input)),
        (Text(a), Text(b)) => Box::new(move |input| a(input) == b(input)),
        (Term, Text(_)) | (Text(_), Term) => Box::new(|_| false),
        _ => return Err("these two can never be equal".into()),
    })
}

fn property(name: &str) -> Parsed {
    Ok(match name {
        "term" => Term,
        "type" => Text(Box::new(|input| input.token.kind.name().to_string())),
        "keyword" => Bool(Box::new(|input| input.token.keyword)),
        "position" => Number(Box::new(|input| input.token.position as i64)),
        "positionLength" => Number(Box::new(|input| i64::from(input.token.length))),
        "positionIncrement" => Number(Box::new(|input| {
            (input.token.position + 1 - input.previous.map_or(0, |previous| previous + 1)) as i64
        })),
        "startOffset" => Number(Box::new(|input| offset(input, input.token.start))),
        "endOffset" => Number(Box::new(|input| offset(input, input.token.end))),
        _ => return Err(format!("property [{name}] of [token] is not known")),
    })
}

fn offset(input: &Input<'_>, byte: usize) -> i64 {
    input.offsets.get(byte).or(input.offsets.last()).map_or(0, |at| *at as i64)
}

/// `getType()` is the same as `type`.
fn getter(name: &str) -> Parsed {
    let name = name.strip_prefix("get").or(name.strip_prefix("is")).unwrap_or_default();
    let first = name.chars().next().map(|c| c.to_ascii_lowercase());
    property(&first.into_iter().chain(name.chars().skip(1)).collect::<String>())
}

fn term_method(name: &str, arguments: Vec<Expression>) -> Parsed {
    let text = |input: &Input<'_>| input.token.text.clone();
    match (name, arguments.as_slice()) {
        ("toString", []) => Ok(Text(Box::new(text))),
        ("length", []) => Ok(Number(Box::new(|input| unicode::utf16_len(&input.token.text) as i64))),
        ("equals", [Text(_)]) => Ok(Bool(Box::new(|_| false))),
        _ => {
            Err(format!("method [{name}] of [token.term] is not supported; [token.term.toString()] has more"))
        }
    }
}

fn method(text: Eval<String>, name: &str, mut arguments: Vec<Expression>) -> Parsed {
    let argument = arguments.pop();
    if !arguments.is_empty() {
        return Err(format!("method [{name}] with several arguments is not supported"));
    }
    Ok(match (name, argument) {
        ("toString", None) => Text(text),
        ("length", None) => Number(Box::new(move |input| unicode::utf16_len(&text(input)) as i64)),
        ("isEmpty", None) => Bool(Box::new(move |input| text(input).is_empty())),
        ("toLowerCase", None) => Text(Box::new(move |input| text(input).to_lowercase())),
        ("toUpperCase", None) => Text(Box::new(move |input| text(input).to_uppercase())),
        ("trim", None) => Text(Box::new(move |input| text(input).trim_matches(|c| c <= ' ').to_string())),
        ("equals" | "startsWith" | "endsWith" | "contains" | "equalsIgnoreCase", Some(Text(other))) => {
            let test: fn(&str, &str) -> bool = match name {
                "equals" => |a, b| a == b,
                "startsWith" => |a, b| a.starts_with(b),
                "endsWith" => |a, b| a.ends_with(b),
                "contains" => |a, b| a.contains(b),
                _ => |a, b| a.to_lowercase() == b.to_lowercase(),
            };
            Bool(Box::new(move |input| test(&text(input), &other(input))))
        }
        ("indexOf", Some(Text(other))) => Number(Box::new(move |input| {
            let text = text(input);
            text.find(&other(input)).map_or(-1, |at| unicode::utf16_len(&text[..at]) as i64)
        })),
        _ => return Err(format!("method [{name}] is not supported")),
    })
}
