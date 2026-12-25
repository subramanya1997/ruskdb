//! Mustache templates, as search templates and `_render/template` use them.

use ruskdb_common::Cause;
use serde_json::Value as Json;

use crate::cycles;
use crate::error::{Result, ScriptError, Thrown, exception_name, null_pointer, throw};
use crate::json;
use crate::map::MapKind;
use crate::meter::{self, Limits};
use crate::text::Out;
use crate::types;
use crate::value::Value;

/// What a template makes, which decides how `{{name}}` escapes its value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Escape {
    /// `application/json`
    #[default]
    Json,
    /// `text/plain`
    Nothing,
    /// `application/x-www-form-urlencoded`
    Url,
}

/// A template ready to be filled in, from many threads.
#[derive(Debug)]
pub struct Template {
    source: String,
    codes: Vec<Code>,
    escape: Escape,
}

#[derive(Debug)]
struct Code {
    line: u32,
    what: What,
}

#[derive(Debug)]
enum What {
    Text(String),
    /// `{{name}}`, or `{{{name}}}` without escapes.
    Value {
        name: String,
        escaped: bool,
    },
    /// `{{#name}}`, or `{{^name}}` if not `wanted`.
    Section {
        name: String,
        wanted: bool,
        body: Vec<Code>,
    },
    /// `{{$name}}`, which may be replaced in other templates. There are none.
    Plain(Vec<Code>),
    ToJson(Box<Code>),
    Join {
        with: String,
        of: Box<Code>,
    },
    Url(Vec<Code>),
}

/// Characters a rendered template may have, as in Elasticsearch.
const MAX_RESULT: usize = 1 << 20;
/// Sections inside each other.
const DEEP: u32 = 400;
/// Steps and memory for one template.
const LIMITS: Limits = Limits { loop_iterations: 0, memory: 64 << 20, work: 20_000_000 };

impl Template {
    pub fn compile(source: &str, escape: Escape) -> std::result::Result<Template, Box<ScriptError>> {
        let mut parser =
            Parser { rest: source, line: 1, column: 0, open: "{{".into(), close: "}}".into(), depth: 0 };
        match parser.block(None, true) {
            Ok(codes) => Ok(Template { source: source.to_string(), codes, escape }),
            Err(error) => Err(Box::new(ScriptError {
                kind: "script_exception",
                reason: error.message.clone(),
                script_stack: Vec::new(),
                script: source.to_string(),
                lang: "mustache",
                position: None,
                cause: Cause {
                    kind: exception_name(error.class.name()),
                    reason: Some(error.message),
                    cause: None,
                },
                explained: None,
                inner: None,
            })),
        }
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// Fills in the template with parameters: a JSON object or null.
    pub fn render(&self, params: &Json) -> std::result::Result<String, Box<ScriptError>> {
        let owner = cycles::new_owner();
        let rendered = {
            let _owned = cycles::own(owner);
            let _limits = meter::enter(&LIMITS, meter::live());
            let mut page = Page { text: Out::new(), units: 0 };
            let mut filler =
                Filler { scopes: vec![json::from_json(params, MapKind::Hash)], escape: self.escape };
            filler.all(&self.codes, &mut page).map(|()| page.text.finish())
        };
        cycles::disown(owner);
        rendered.map_err(|thrown| Box::new(self.explain(&thrown)))
    }

    #[cold]
    fn explain(&self, thrown: &Thrown) -> ScriptError {
        let cause = Cause::from(&**thrown);
        let full = cause.cause.as_ref().is_some_and(|inner| inner.kind == "size_limit_exceeded_exception");
        let (kind, reason) = match full {
            true => ("parse_exception", "Mustache script result size limit exceeded"),
            false => ("general_script_exception", "Error running the template"),
        };
        ScriptError {
            kind,
            reason: reason.to_string(),
            script_stack: Vec::new(),
            script: self.source.clone(),
            lang: "mustache",
            position: None,
            cause,
            explained: None,
            inner: None,
        }
    }
}

// Reading.

struct Mistake {
    class: types::ClassId,
    message: String,
}

type Parsed<T> = std::result::Result<T, Mistake>;

struct Parser<'a> {
    rest: &'a str,
    line: u32,
    column: usize,
    open: String,
    close: String,
    depth: u32,
}

/// Text goes to the text before it, if there is any.
fn push_text(codes: &mut Vec<Code>, line: u32, text: &mut String) {
    let more = std::mem::take(text);
    if more.is_empty() {
        return;
    }
    match codes.last_mut() {
        Some(Code { what: What::Text(before), .. }) => before.push_str(&more),
        _ => codes.push(Code { line, what: What::Text(more) }),
    }
}

impl<'a> Parser<'a> {
    fn fail<T>(&self, why: impl std::fmt::Display) -> Parsed<T> {
        let message = format!("{why} @[query-template:{}]", self.line);
        Err(Mistake { class: types::MUSTACHE, message })
    }

    /// Goes past some of the source, counting lines and columns.
    fn advance(&mut self, bytes: usize) -> &'a str {
        let (taken, rest) = self.rest.split_at(bytes);
        self.rest = rest;
        self.line += taken.matches('\n').count() as u32;
        match taken.rfind('\n') {
            Some(at) => self.column = taken[at + 1..].encode_utf16().count(),
            None => self.column += taken.encode_utf16().count(),
        }
        taken
    }

    /// What is between two tags, or to the end of the template.
    ///
    /// A line that has only the tags of a section and blanks leaves nothing
    /// behind. The library Elasticsearch uses decides this while it reads, so
    /// that lines with more on them lose some blanks too, and so do ours:
    /// `after_section` drops the end of a line that was blank up to there,
    /// and `line_start` the blanks before a closing tag.
    fn block(&mut self, tag: Option<&str>, starts_line: bool) -> Parsed<Vec<Code>> {
        let mut codes = Vec::new();
        let mut text = String::new();
        let mut after_section = tag.is_some();
        let mut blank = true;
        let mut line_start = starts_line;
        let first_line = self.line;
        while let Some(c) = self.rest.chars().next() {
            if c == '\n' || self.rest.starts_with("\r\n") {
                let end = self.advance(if c == '\n' { 1 } else { 2 });
                if !(after_section && blank) {
                    text.push_str(end);
                }
                push_text(&mut codes, self.line, &mut text);
                (after_section, blank, line_start) = (false, true, true);
                continue;
            }
            if !self.rest.starts_with(&self.open) {
                let end = self.rest.find(['\n', '\r']).unwrap_or(self.rest.len());
                let end = self.rest[..end].find(&self.open).unwrap_or(end).max(c.len_utf8());
                let plain = self.advance(end);
                blank = blank && plain.chars().all(|c| matches!(c, ' ' | '\t' | '\r'));
                text.push_str(plain);
                continue;
            }
            self.advance(self.open.len());
            let command = self.rest.chars().next();
            if matches!(command, Some('#' | '^' | '<' | '$')) {
                let line = self.line;
                let name = self.name(1)?;
                let body = self.section(&name, line_start && blank)?;
                if !blank || self.line == line {
                    push_text(&mut codes, line, &mut text);
                }
                text.clear();
                after_section = self.line != line;
                let what = self.meaning(command, name, body)?;
                codes.push(Code { line, what });
                line_start = false;
                continue;
            }
            if command == Some('/') {
                let name = self.name(1)?;
                if !(line_start && blank) {
                    push_text(&mut codes, self.line, &mut text);
                }
                if tag != Some(&name) {
                    let tag = tag.unwrap_or("null");
                    let line = self.line;
                    return self.fail(format!(
                        "Mismatched start/end tags: {tag} != {name} in query-template:{line}"
                    ));
                }
                return Ok(codes);
            }
            push_text(&mut codes, self.line, &mut text);
            let line = self.line;
            if let Some(what) = self.single(command)? {
                codes.push(Code { line, what });
            }
            line_start = false;
        }
        if let Some(tag) = tag {
            self.line = first_line;
            return self.fail(format!("Failed to close '{tag}' tag"));
        }
        push_text(&mut codes, self.line, &mut text);
        Ok(codes)
    }

    /// The rest of a tag, without what tells its kind.
    fn name(&mut self, skip: usize) -> Parsed<String> {
        let Some(end) = self.rest.find(&self.close) else {
            self.advance(self.rest.len());
            return self.fail("Improperly closed variable");
        };
        let name = self.advance(end)[skip..].trim().to_string();
        self.advance(self.close.len());
        Ok(name)
    }

    /// What is inside a section. The first line of an unclosed one is where
    /// the mistake is.
    fn section(&mut self, name: &str, starts_line: bool) -> Parsed<Vec<Code>> {
        if self.depth == DEEP {
            return self.fail(format!("More than {DEEP} sections inside each other"));
        }
        self.depth += 1;
        let body = self.block(Some(name), starts_line)?;
        self.depth -= 1;
        Ok(body)
    }

    fn meaning(&self, command: Option<char>, name: String, mut body: Vec<Code>) -> Parsed<What> {
        let mut only = |function: &str| match (body.pop(), body.len()) {
            (Some(code), 0) => Ok(Box::new(code)),
            _ => {
                let message =
                    format!("Mustache function [{function}] must contain one and only one identifier");
                Err(Mistake { class: types::MUSTACHE, message })
            }
        };
        match command {
            Some('^') => return Ok(What::Section { name, wanted: false, body }),
            Some('$') => return Ok(What::Plain(body)),
            Some('<') => {
                let message = format!("Template {name} not found");
                return Err(Mistake { class: types::MUSTACHE_NOT_FOUND, message });
            }
            _ => {}
        }
        let lower = name.to_ascii_lowercase();
        if lower == "tojson" {
            return Ok(What::ToJson(only("toJson")?));
        }
        if lower == "url" {
            return Ok(What::Url(body));
        }
        if lower == "join" {
            return Ok(What::Join { with: ",".to_string(), of: only("join")? });
        }
        let delimiter = name
            .split_at_checked(16)
            .filter(|(start, _)| start.eq_ignore_ascii_case("join delimiter='"))
            .and_then(|(_, rest)| rest.strip_suffix('\''));
        match delimiter {
            Some(with) => Ok(What::Join { with: with.to_string(), of: only("join")? }),
            None => Ok(What::Section { name, wanted: true, body }),
        }
    }

    /// A tag that stands alone.
    fn single(&mut self, command: Option<char>) -> Parsed<Option<What>> {
        match command {
            Some('!' | '%') => self.name(1).map(|_| None),
            Some('=') => self.delimiters().map(|()| None),
            Some('&') => Ok(Some(What::Value { name: self.name(1)?, escaped: false })),
            Some('{') => self.unescaped().map(Some),
            Some('>') => {
                let name = self.name(1)?;
                let message = format!("Cannot expand '{name}' because partial templates are not supported");
                Err(Mistake { class: types::MUSTACHE, message })
            }
            _ => {
                let name = self.name(0)?;
                if name.is_empty() {
                    return self.fail("Empty mustache");
                }
                Ok(Some(What::Value { name, escaped: true }))
            }
        }
    }

    /// `{{{name}}}`
    fn unescaped(&mut self) -> Parsed<What> {
        let mut name = self.name(1)?;
        let closed = match self.close.starts_with("}}") {
            true => self.rest.starts_with('}').then(|| self.advance(1)).is_some(),
            false => name.pop() == Some('}'),
        };
        if !closed {
            let (line, column) = (self.line, self.column);
            return self
                .fail(format!("Improperly closed variable: {name} in query-template:{line}@{column}"));
        }
        Ok(What::Value { name: name.trim().to_string(), escaped: false })
    }

    /// `{{=<% %>=}}`
    fn delimiters(&mut self) -> Parsed<()> {
        self.advance(1);
        let end = self.rest.find('=').unwrap_or(self.rest.len());
        let text = self.advance(end).trim().to_string();
        let mut parts = text.split_ascii_whitespace();
        let (Some(open), Some(close), None) = (parts.next(), parts.next(), parts.next()) else {
            return self.fail(format!("Invalid delimiter string: {text}"));
        };
        let after = 1 + self.close.len();
        if !self.rest.is_empty() && self.rest.get(1..after) != Some(&self.close) {
            return self.fail(format!("Invalid delimiter string: {text}"));
        }
        self.advance(after.min(self.rest.len()));
        (self.open, self.close) = (open.to_string(), close.to_string());
        Ok(())
    }
}

// Filling in.

struct Page {
    text: Out,
    /// Its length as Java counts.
    units: usize,
}

impl Page {
    fn push(&mut self, more: &str) -> Result<()> {
        meter::work(1 + more.len() / 64);
        self.units += if more.is_ascii() { more.len() } else { more.encode_utf16().count() };
        if self.units > MAX_RESULT {
            return Err(self.full(more));
        }
        self.text.push(more)
    }

    #[cold]
    fn full(&self, more: &str) -> Thrown {
        let start: String = self.text.so_far().chars().chain(more.chars()).take(20).collect();
        let units = self.units;
        let message =
            format!("String [{start}...] has size [{units}] which exceeds the size limit [{MAX_RESULT}]");
        throw(types::SIZE_LIMIT, message)
    }
}

struct Filler {
    /// What names are looked up in, the innermost last.
    scopes: Vec<Value>,
    escape: Escape,
}

impl Filler {
    fn all(&mut self, codes: &[Code], page: &mut Page) -> Result<()> {
        for code in codes {
            meter::work(1);
            meter::check(None)?;
            self.one(code, page).map_err(|thrown| failed(code, thrown))?;
        }
        Ok(())
    }

    fn one(&mut self, code: &Code, page: &mut Page) -> Result<()> {
        match &code.what {
            What::Text(text) => page.push(text),
            What::Value { name, escaped } => {
                let text = shown(&self.find(name).unwrap_or_default())?;
                if *escaped { self.push_escaped(&text, page) } else { page.push(&text) }
            }
            What::Section { name, wanted, body } => {
                let value = self.find(name).unwrap_or_default();
                match (truth(&value), wanted) {
                    (true, true) => self.section(value, body, page),
                    (false, false) => self.all(body, page),
                    _ => Ok(()),
                }
            }
            What::Plain(body) => self.all(body, page),
            What::ToJson(of) => {
                let name = self.text_of(std::slice::from_ref(of))?;
                match self.find(&name) {
                    None | Some(Value::Null) => Ok(()),
                    Some(value @ (Value::Map(_) | Value::List(_))) => page.push(&json::write(&value)?),
                    Some(value) => page.push(&shown(&value)?),
                }
            }
            What::Join { with, of } => {
                let name = self.text_of(std::slice::from_ref(of))?;
                let Some(Value::List(items)) = self.find(&name) else { return page.push(&name) };
                for at in 0..items.len() {
                    if at > 0 {
                        page.push(with)?;
                    }
                    let item = items.get(at).unwrap_or_default();
                    let text = item.to_text()?;
                    if item.is_null() {
                        return Err(null_pointer("an item of the list is null"));
                    }
                    page.push(&text)?;
                }
                Ok(())
            }
            What::Url(body) => {
                let text = self.text_of(body)?;
                page.push(&url_encoded(&text)?)
            }
        }
    }

    /// Renders on the side.
    fn text_of(&mut self, codes: &[Code]) -> Result<String> {
        let mut page = Page { text: Out::new(), units: 0 };
        self.all(codes, &mut page)?;
        Ok(page.text.finish())
    }

    fn section(&mut self, value: Value, body: &[Code], page: &mut Page) -> Result<()> {
        let Value::List(items) = value else { return self.inside(value, body, page) };
        for at in 0..items.len() {
            meter::work(1);
            self.inside(items.get(at).unwrap_or_default(), body, page)?;
        }
        Ok(())
    }

    fn inside(&mut self, scope: Value, body: &[Code], page: &mut Page) -> Result<()> {
        self.scopes.push(scope);
        let done = self.all(body, page);
        self.scopes.pop();
        done
    }

    /// Looks for a name in every scope, first as it stands and then as a path.
    fn find(&self, name: &str) -> Option<Value> {
        meter::work(self.scopes.len());
        let mut scopes = self.scopes.iter().rev().filter(|scope| !scope.is_null());
        if name == "." {
            return scopes.next().cloned();
        }
        scopes.find_map(|scope| {
            member(scope, name)
                .or_else(|| name.split('.').try_fold(scope.clone(), |value, part| member(&value, part)))
        })
    }

    fn push_escaped(&self, text: &str, page: &mut Page) -> Result<()> {
        match self.escape {
            Escape::Nothing => page.push(text),
            Escape::Url => page.push(&url_encoded(text)?),
            Escape::Json => {
                let mut plain = 0;
                for (at, byte) in text.bytes().enumerate() {
                    if byte >= b' ' && byte != b'"' && byte != b'\\' {
                        continue;
                    }
                    page.push(&text[plain..at])?;
                    plain = at + 1;
                    match byte {
                        b'"' => page.push("\\\"")?,
                        b'\\' => page.push("\\\\")?,
                        b'\n' => page.push("\\n")?,
                        b'\r' => page.push("\\r")?,
                        b'\t' => page.push("\\t")?,
                        0x08 => page.push("\\b")?,
                        0x0c => page.push("\\f")?,
                        other => page.push(&format!("\\u{other:04X}"))?,
                    }
                }
                page.push(&text[plain..])
            }
        }
    }
}

#[cold]
fn failed(code: &Code, thrown: Thrown) -> Thrown {
    if thrown.class == types::MUSTACHE {
        return thrown;
    }
    let what = match &code.what {
        What::Value { name, .. } => format!("Failed to get value for {name}"),
        What::ToJson(_) | What::Join { .. } | What::Url(_) => "Function failure".to_string(),
        _ => "Failed to write".to_string(),
    };
    throw(types::MUSTACHE, format!("{what} @[query-template:{}]", code.line)).because(&thrown)
}

fn member(of: &Value, name: &str) -> Option<Value> {
    match of {
        Value::Map(map) => map.get_str(name),
        Value::List(items) if name == "size" => Some(Value::Int(items.len() as i32)),
        Value::List(items) => items.get(name.parse::<u32>().ok()? as usize),
        _ => None,
    }
}

fn truth(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::List(items) => items.len() > 0,
        Value::Str(text) => text.len() > 0,
        _ => true,
    }
}

/// A value as `{{name}}` shows it. Lists look like maps by position, though
/// not those inside others.
fn shown(value: &Value) -> Result<String> {
    let items = match value {
        Value::Null => return Ok(String::new()),
        Value::List(items) => items,
        other => return Ok(other.to_text()?.to_string()),
    };
    let mut out = Out::new();
    for at in 0..items.len() {
        out.push(if at == 0 { "{" } else { ", " })?;
        out.push(&at.to_string())?;
        out.push("=")?;
        items.get(at).unwrap_or_default().show(&mut out)?;
    }
    out.push(if items.len() == 0 { "{}" } else { "}" })?;
    Ok(out.finish())
}

/// `URLEncoder.encode`: as forms are sent, with `+` for a blank.
fn url_encoded(text: &str) -> Result<String> {
    let mut out = Out::new();
    for byte in text.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                out.push_char(byte as char)?
            }
            b' ' => out.push("+")?,
            other => out.push(&format!("%{other:02X}"))?,
        }
    }
    Ok(out.finish())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn render(source: &str, params: Json) -> String {
        match Template::compile(source, Escape::Json).and_then(|template| template.render(&params)) {
            Ok(text) => text,
            Err(error) => format!("{}: {}", error.kind, error.reason),
        }
    }

    #[test]
    fn sections_and_paths() {
        let params = json!({"user": {"name": "Ada", "tags": ["x", "y"]}, "open": true, "none": []});
        assert_eq!(
            render("{{#user}}{{name}}:{{#tags}}<{{.}}>{{/tags}}{{/user}}", params.clone()),
            "Ada:<x><y>"
        );
        assert_eq!(render("{{user.tags.1}} {{user.tags.size}} {{user.none}}|", params.clone()), "y 2 |");
        assert_eq!(render("{{#open}}a{{/open}}{{^open}}b{{/open}}{{^none}}c{{/none}}", params), "ac");
    }

    #[test]
    fn values_are_escaped_for_json() {
        let params = json!({"text": "a \"quote\"\n", "size": 1e100});
        assert_eq!(render("{{text}}|{{size}}", params.clone()), "a \\\"quote\\\"\\n|1.0E100");
        assert_eq!(render("{{{text}}}", params), "a \"quote\"\n");
    }

    #[test]
    fn functions() {
        let params = json!({"ids": [1, 2], "filter": {"b": [true, null]}, "q": "a b/c"});
        assert_eq!(render("{{#toJson}}filter{{/toJson}}", params.clone()), r#"{"b":[true,null]}"#);
        assert_eq!(render("{{#join}}ids{{/join}}", params.clone()), "1,2");
        assert_eq!(
            render("{{#join delimiter=' or '}}ids{{/join delimiter=' or '}}", params.clone()),
            "1 or 2"
        );
        assert_eq!(render("{{#url}}{{q}}?{{/url}}", params), "a+b%2Fc%3F");
    }

    #[test]
    fn lines_of_sections_disappear() {
        let source = "[\n  {{#on}}\n  1,\n  {{/on}}\n  2\n]";
        assert_eq!(render(source, json!({"on": true})), "[\n  1,\n  2\n]");
    }

    #[test]
    fn what_cannot_be_read_or_rendered_is_an_error() {
        let expected =
            "script_exception: Mismatched start/end tags: a != b in query-template:2 @[query-template:2]";
        assert_eq!(render("{{#a}}\n{{/b}}", json!({})), expected);
        assert_eq!(
            render("{{#a}}", json!({})),
            "script_exception: Failed to close 'a' tag @[query-template:1]"
        );
        let nested = format!("{}{}", "{{#a}}".repeat(9_000), "{{/a}}".repeat(9_000));
        assert!(render(&nested, json!({"a": 1})).contains("sections inside each other"));
        let bomb = format!("{}x{}", "{{#a}}".repeat(30), "{{/a}}".repeat(30));
        assert!(render(&bomb, json!({"a": [1, 2, 3, 4]})).contains("limit exceeded"));
        let silent = format!("{}{}", "{{#a}}".repeat(30), "{{/a}}".repeat(30));
        assert!(render(&silent, json!({"a": [1, 2, 3, 4]})).starts_with("general_script_exception"));
    }
}
