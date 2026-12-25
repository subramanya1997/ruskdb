//! Processors that take fields out of a text: `grok`, `dissect`, `kv`,
//! `csv`, `json` and `uri_parts`.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, LazyLock};

use moka::sync::Cache;
use ruskdb_common::Problem;
use ruskdb_extract::{Dissect, Expression, Found, Grok, Kind, Naming, Replacement, Uri};

use super::text::took_too_long;
use super::{Made, Processor};
use crate::config::{Options, wrapped, wrong};
use crate::document::Document;
use crate::error::{Result, class_cast, illegal, not_a_number, thrown};
use crate::path::Path;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::template::Field;
use crate::value::{Map, Unreadable, Value, read_first};

#[derive(Debug)]
struct GrokStep {
    field: Path,
    grok: Arc<Grok>,
    /// Where the values go, by the names in the patterns.
    targets: BTreeMap<String, Path>,
    trace: bool,
    ignore_missing: bool,
}

/// What a set of patterns is made of.
type Patterns = (Vec<String>, BTreeMap<String, String>, bool);

/// Compiled patterns, which take long to make and much room. Pipelines are
/// read anew whenever one of them changes.
static GROKS: LazyLock<Cache<Patterns, Result<Arc<Grok>, String>>> = LazyLock::new(|| {
    let weigh = |_: &Patterns, grok: &Result<Arc<Grok>, String>| {
        grok.as_ref().map_or(1000, |grok| grok.room() as u32)
    };
    Cache::builder().weigher(weigh).max_capacity(128 << 20).build()
});

pub fn grok(options: &mut Options, making: &mut Making) -> Made {
    let field = options.text("field")?;
    let patterns =
        options.list("patterns")?.ok_or_else(|| wrong("patterns", "required property is missing"))?;
    let trace = options.flag("trace_match", false)?;
    let ignore_missing = options.flag("ignore_missing", false)?;
    let ecs = match options.text_if_any("ecs_compatibility")?.as_deref() {
        None | Some("disabled") => false,
        Some("v1") => true,
        Some(other) => return Err(wrong("ecs_compatibility", format!("unsupported mode '{other}'"))),
    };
    if patterns.is_empty() {
        return Err(wrong("patterns", "List of patterns must not be empty"));
    }
    let own = options.map("pattern_definitions")?.unwrap_or_default();
    let shown: Vec<String> = patterns.iter().map(Value::show).collect();
    let refused = |why: &str| {
        wrong("patterns", format!("Invalid regex pattern found in: [{}]. {why}", shown.join(", ")))
    };
    let text = |value: Value| match value {
        Value::Str(text) => Ok(text),
        other => Err(refused(&class_cast(other.class(), "java.lang.String").reason)),
    };
    let own = own.into_iter().map(|(name, pattern)| Ok((name, text(pattern)?))).collect::<Result<_>>()?;
    let patterns = patterns.into_iter().map(text).collect::<Result<Vec<_>>>()?;
    let key = (patterns, own, ecs);
    let compile = || {
        let (patterns, own, ecs) = &key;
        let patterns: Vec<&str> = patterns.iter().map(String::as_str).collect();
        Grok::new(&patterns, own, if *ecs { Naming::Ecs } else { Naming::Legacy }).map(Arc::new)
    };
    let grok = GROKS.get_with_by_ref(&key, compile).map_err(|why| refused(&why))?;
    making.takes(grok.room())?;
    let targets = grok.names().map(|name| Ok((name.to_string(), Path::new(name)?)));
    let targets = targets.collect::<Result<_>>()?;
    Ok(Box::new(GrokStep { field: Path::new(&field)?, grok, targets, trace, ignore_missing }))
}

/// The value of a group, as the type that the pattern asks for.
fn typed(found: &Found) -> Result<Value> {
    let text = found.text;
    let wrong = || not_a_number(text);
    Ok(match found.kind {
        Kind::Text => text.into(),
        Kind::Int => Value::Int(text.parse().map_err(|_| wrong())?),
        Kind::Long => Value::Long(text.parse().map_err(|_| wrong())?),
        Kind::Float => Value::Float(super::convert::single(text)?),
        Kind::Double => Value::Double(super::convert::decimal(text)?),
        Kind::Boolean => Value::Bool(text.eq_ignore_ascii_case("true")),
    })
}

impl Processor for GrokStep {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let Some(text) = document.text(&self.field, self.ignore_missing)? else { return Ok(Flow::Next) };
        let found = self.grok.extract(text).map_err(|_| {
            let reason = "grok pattern matching was interrupted: it takes too many steps on this text";
            thrown("runtime_exception", reason)
        })?;
        let Some((at, found)) = found else {
            let reason = format!("Provided Grok expressions do not match field value: [{text}]");
            return Err(illegal(reason).into());
        };
        let mut values: Vec<(&Path, Value)> = Vec::new();
        for group in &found {
            let Some(path) = self.targets.get(group.name) else { continue };
            let value = typed(group)?;
            match values.iter_mut().find(|(known, _)| known.text == path.text) {
                // Several groups by one name make a list.
                Some((_, Value::List(items))) => items.push(value),
                Some((_, there)) => *there = Value::List(vec![std::mem::take(there), value]),
                None => values.push((path, value)),
            }
        }
        for (path, value) in values {
            document.set(path, value)?;
        }
        if self.trace {
            document.ingest.insert("_grok_match_index".to_string(), at.to_string().into());
        }
        Ok(Flow::Next)
    }
}

#[derive(Debug)]
struct DissectStep {
    field: Path,
    pattern: String,
    dissect: Dissect,
    ignore_missing: bool,
}

pub fn dissect(options: &mut Options, _: &mut Making) -> Made {
    let field = options.text("field")?;
    let pattern = options.text("pattern")?;
    let separator = options.text_if_any("append_separator")?.unwrap_or_default();
    let ignore_missing = options.flag("ignore_missing", false)?;
    let dissect = Dissect::new(&pattern, &separator).map_err(|why| {
        let class = match why.kind {
            "key_parse" => "org.elasticsearch.dissect.DissectException$KeyParse",
            _ => "org.elasticsearch.dissect.DissectException$PatternParse",
        };
        wrapped(class, thrown(why.kind, why.reason))
    })?;
    Ok(Box::new(DissectStep { field: Path::new(&field)?, pattern, dissect, ignore_missing }))
}

impl Processor for DissectStep {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let Some(text) = document.text(&self.field, self.ignore_missing)? else { return Ok(Flow::Next) };
        let found = self.dissect.extract(text).ok_or_else(|| {
            let what = format!("dissect pattern: {} against source: {text}", self.pattern);
            thrown("find_match", format!("Unable to find match for {what}"))
        })?;
        for (name, value) in found {
            document.set(&Path::new(&name)?, value)?;
        }
        Ok(Flow::Next)
    }
}

/// An expression whose mistakes are told when it is used.
type Later = Result<Expression, String>;

fn ready(expression: &Later) -> Result<&Expression> {
    expression.as_ref().map_err(|why| Problem::bad("pattern_syntax_exception", why.clone()))
}

/// Takes apart `a=1 b=2`.
#[derive(Debug)]
struct KeyValue {
    field: Field,
    fields: Later,
    values: Later,
    /// How values are split, as it was given.
    shown: String,
    include: Option<HashSet<String>>,
    exclude: HashSet<String>,
    target: Option<Field>,
    prefix: String,
    strip_brackets: bool,
    trim_key: Option<Expression>,
    trim_value: Option<Expression>,
    ignore_missing: bool,
}

pub fn kv(options: &mut Options, making: &mut Making) -> Made {
    let field = options.field("field")?;
    let target = options.text_if_any("target_field")?.map(|name| Field::new(&name)).transpose()?;
    let fields = making.expression(&options.text("field_split")?)?;
    let shown = options.text("value_split")?;
    let values = making.expression(&shown)?;
    let include = options.texts("include_keys")?.map(HashSet::from_iter);
    let exclude = options.texts("exclude_keys")?.map(HashSet::from_iter).unwrap_or_default();
    let ignore_missing = options.flag("ignore_missing", false)?;
    let mut trim = |name: &str| match options.text_if_any(name)? {
        None => Ok(None),
        // The characters are written as in an expression: `a-z` is a range.
        Some(chars) => {
            making.expression(&format!("(^([{chars}]+))|([{chars}]+$)"))?.map(Some).map_err(|why| {
                let cause = Problem::bad("pattern_syntax_exception", why);
                wrapped("java.util.regex.PatternSyntaxException", cause)
            })
        }
    };
    let (trim_key, trim_value) = (trim("trim_key")?, trim("trim_value")?);
    let strip_brackets = options.flag("strip_brackets", false)?;
    let prefix = options.text_if_any("prefix")?.unwrap_or_default();
    Ok(Box::new(KeyValue {
        field,
        fields,
        values,
        shown,
        include,
        exclude,
        target,
        prefix,
        strip_brackets,
        trim_key,
        trim_value,
        ignore_missing,
    }))
}

fn trimmed_by<'t>(text: &'t str, by: &Option<Expression>) -> Result<std::borrow::Cow<'t, str>> {
    match by {
        None => Ok(text.into()),
        Some(by) => by.replace_all(text, &Replacement::new(""), usize::MAX).map_err(|_| took_too_long()),
    }
}

impl Processor for KeyValue {
    fn run(&self, document: &mut Document, run: &mut Run) -> Result<Flow, Failed> {
        let path = self.field.path(document)?;
        let Some(text) = document.text(&path, self.ignore_missing)? else { return Ok(Flow::Next) };
        let target = self.target.as_ref().map(|target| target.path(document)).transpose()?;
        let start = target.map_or(String::new(), |target| format!("{}.", target.text)) + &self.prefix;
        let (fields, values) = (ready(&self.fields)?, ready(&self.values)?);
        let text = text.to_string();
        for part in fields.split(&text, false).map_err(|_| took_too_long())? {
            run.check()?;
            let halves = values.split_most(part, 2, true).map_err(|_| took_too_long())?;
            let [key, value] = halves[..] else {
                let reason = format!("field [{}] does not contain value_split [{}]", path.text, self.shown);
                return Err(illegal(reason).into());
            };
            let key = trimmed_by(key, &self.trim_key)?;
            let wanted = self.include.as_ref().is_none_or(|include| include.contains(&*key));
            if !wanted || self.exclude.contains(&*key) {
                continue;
            }
            let value = trimmed_by(value, &self.trim_value)?;
            let mut value: &str = &value;
            if self.strip_brackets {
                value = value.strip_prefix(['(', '[', '<', '"', '\'']).unwrap_or(value);
                value = value.strip_suffix([')', ']', '>', '"', '\'']).unwrap_or(value);
            }
            let path = Path::new(&format!("{start}{key}"))?;
            match document.has(&path) {
                true => document.append(&path, vec![value.into()], true)?,
                false => document.set(&path, value)?,
            }
        }
        Ok(Flow::Next)
    }
}

#[derive(Debug)]
struct Csv {
    field: Path,
    targets: Vec<Path>,
    separator: char,
    quote: char,
    trim: bool,
    empty: Option<Value>,
    ignore_missing: bool,
}

pub fn csv(options: &mut Options, _: &mut Making) -> Made {
    let field = options.text("field")?;
    let targets = options
        .texts("target_fields")?
        .ok_or_else(|| wrong("target_fields", "required property is missing"))?;
    if targets.is_empty() {
        return Err(wrong("target_fields", "target fields list can't be empty"));
    }
    let mut only = |name: &str, default: char, like: &str| {
        let text = options.text_if_any(name)?;
        let mut chars = text.as_deref().map(str::chars);
        match chars.as_mut().map(|chars| (chars.next(), chars.next())) {
            None => Ok(default),
            Some((Some(one), None)) => Ok(one),
            _ => Err(wrong(name, format!("{name} has to be single character like {like}"))),
        }
    };
    let quote = only("quote", '"', "\" or '")?;
    let separator = only("separator", ',', ", or ;")?;
    let trim = options.flag("trim", false)?;
    let empty = options.take("empty_value");
    let ignore_missing = options.flag("ignore_missing", false)?;
    let targets = targets.iter().map(|target| Path::new(target)).collect::<Result<_>>()?;
    Ok(Box::new(Csv { field: Path::new(&field)?, targets, separator, quote, trim, empty, ignore_missing }))
}

impl Csv {
    /// The cells of a line, at most as many as there are fields for them.
    fn cells(&self, text: &str) -> Result<Vec<String>> {
        let is_blank = |c: char| c == ' ' || c == '\t';
        let mut cells = Vec::new();
        let mut chars = text.chars().enumerate().peekable();
        while cells.len() < self.targets.len() {
            let mut cell = String::new();
            while let Some((_, blank)) = chars.next_if(|(_, c)| is_blank(*c) && *c != self.separator) {
                cell.push(blank);
            }
            match chars.next() {
                None => break,
                Some((_, c)) if c == self.quote => {
                    cell.clear();
                    loop {
                        match chars.next() {
                            None => return Err(illegal("Unmatched quote")),
                            Some((_, c)) if c != self.quote => cell.push(c),
                            // Two of them stand for one.
                            Some(_) if chars.next_if(|(_, c)| *c == self.quote).is_some() => {
                                cell.push(self.quote);
                            }
                            Some(_) => break,
                        }
                    }
                    while chars.next_if(|(_, c)| is_blank(*c) && *c != self.separator).is_some() {}
                    match chars.next() {
                        None => {
                            cells.push(cell);
                            break;
                        }
                        Some((_, c)) if c == self.separator => cells.push(cell),
                        Some((at, c)) => {
                            return Err(illegal(format!("character '{c}' after quoted field at {at}")));
                        }
                    }
                }
                // Nothing but blanks is an empty cell.
                Some((_, c)) if c == self.separator => cells.push(String::new()),
                Some((at, c)) => {
                    if self.trim {
                        cell.clear();
                    }
                    let mut next = Some((at, c));
                    let ended = loop {
                        match next {
                            None => break true,
                            Some((at, c)) if c == self.quote || c == '\n' || c == '\r' => {
                                let reason = format!("Illegal character inside unquoted field at {at}");
                                return Err(illegal(reason));
                            }
                            Some((_, c)) if c == self.separator => break false,
                            Some((_, c)) => cell.push(c),
                        }
                        next = chars.next();
                    };
                    // The last one keeps the blanks behind it.
                    if self.trim && !ended {
                        cell.truncate(cell.trim_end_matches(is_blank).len());
                    }
                    cells.push(cell);
                    if ended {
                        break;
                    }
                }
            }
        }
        Ok(cells)
    }
}

impl Processor for Csv {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let Some(text) = document.text(&self.field, self.ignore_missing)? else { return Ok(Flow::Next) };
        let cells = self.cells(text)?;
        for (cell, target) in cells.into_iter().zip(&self.targets) {
            let value = if cell.is_empty() { self.empty.clone() } else { Some(cell.into()) };
            if let Some(value) = value {
                document.set(target, value)?;
            }
        }
        Ok(Flow::Next)
    }
}

#[derive(Debug)]
struct Json {
    field: Path,
    target: Path,
    to_root: bool,
    merge: bool,
    allow_duplicates: bool,
    strict: bool,
}

pub fn json(options: &mut Options, _: &mut Making) -> Made {
    let field = options.text("field")?;
    let target = options.text_if_any("target_field")?;
    let to_root = options.flag("add_to_root", false)?;
    let allow_duplicates = options.flag("allow_duplicate_keys", false)?;
    let strategy = options.text_if_any("add_to_root_conflict_strategy")?;
    let strict = options.flag("strict_json_parsing", true)?;
    if strategy.is_some() && !to_root {
        let why = "Cannot set `add_to_root_conflict_strategy` if `add_to_root` is false";
        return Err(wrong("add_to_root_conflict_strategy", why));
    }
    let merge = match strategy.as_deref().map(str::to_lowercase).as_deref() {
        None | Some("replace") => false,
        Some("merge") => true,
        Some(_) => {
            let shown = strategy.unwrap_or_default();
            let why = format!("conflict strategy [{shown}] not supported, cannot convert field.");
            return Err(wrong("add_to_root_conflict_strategy", why));
        }
    };
    if target.is_some() && to_root {
        let why = "Cannot set a target field while also setting `add_to_root` to true";
        return Err(wrong("target_field", why));
    }
    let target = Path::new(target.as_deref().unwrap_or(&field))?;
    Ok(Box::new(Json { field: Path::new(&field)?, target, to_root, merge, allow_duplicates, strict }))
}

/// What Elasticsearch says about text that is not JSON.
fn not_json(text: &str, why: Unreadable) -> Problem {
    let (line, column) = (why.line, why.column);
    let shown: String = text.chars().take(500).collect();
    let place = format!("\n at [Source: (String)\"{shown}\"; line: {line}, column: {column}]");
    match why.why {
        None => {
            Problem::bad("x_content_e_o_f_exception", format!("[{line}:{column}] Unexpected end of file"))
                .because(Problem::bad("json_e_o_f_exception", format!("Unexpected end-of-input{place}")))
        }
        Some(why) => Problem::bad("x_content_parse_exception", format!("[{line}:{column}] {why}{place}"))
            .because(Problem::bad("json_parse_exception", format!("{why}{place}"))),
    }
}

impl Json {
    fn read(&self, value: &Value) -> Result<Value> {
        if value.is_null() {
            return Ok(Value::Null);
        }
        let shown;
        let text = match value {
            Value::Str(text) => text,
            other => {
                shown = other.show();
                &shown
            }
        };
        let (value, rest) = read_first(text, self.allow_duplicates).map_err(|why| not_json(text, why))?;
        if self.strict && !rest.is_empty() {
            let reason =
                format!("The input {text} is not valid JSON and the strict_json_parsing parameter is true");
            let problem = illegal(reason);
            return Err(match read_first(rest, false) {
                Ok(_) => problem,
                Err(why) => problem.because(not_json(rest, why)),
            });
        }
        Ok(value)
    }
}

impl Processor for Json {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let value = self.read(document.get(&self.field)?)?;
        match value {
            Value::Map(members) if self.to_root => document.add(members, self.merge)?,
            _ if self.to_root => {
                return Err(illegal("cannot add non-map fields to root of document").into());
            }
            value => document.set(&self.target, value)?,
        }
        Ok(Flow::Next)
    }
}

#[derive(Debug)]
struct UriParts {
    field: Path,
    target: Path,
    keep_original: bool,
    remove_if_successful: bool,
    ignore_missing: bool,
}

pub fn uri_parts(options: &mut Options, _: &mut Making) -> Made {
    let field = options.text("field")?;
    let target = options.text_if_any("target_field")?;
    let keep_original = options.flag("keep_original", true)?;
    let remove_if_successful = options.flag("remove_if_successful", false)?;
    let ignore_missing = options.flag("ignore_missing", false)?;
    let target = Path::new(target.as_deref().unwrap_or("url"))?;
    Ok(Box::new(UriParts {
        field: Path::new(&field)?,
        target,
        keep_original,
        remove_if_successful,
        ignore_missing,
    }))
}

impl Processor for UriParts {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let Some(text) = document.text(&self.field, self.ignore_missing)? else { return Ok(Flow::Next) };
        let uri = Uri::parse(text).ok_or_else(|| illegal(format!("unable to parse URI [{text}]")))?;
        let mut parts = Map::new();
        if self.keep_original {
            parts.insert("original".to_string(), text.into());
        }
        let (user, password) = uri.user().unzip();
        for (name, value) in [
            ("scheme", uri.scheme.as_deref()),
            ("domain", uri.domain.as_deref()),
            ("path", uri.path.as_deref()),
            ("extension", uri.extension()),
            ("query", uri.query.as_deref()),
            ("fragment", uri.fragment.as_deref()),
            ("user_info", uri.user_info.as_deref()),
            ("username", user),
            ("password", password),
        ] {
            if let Some(value) = value {
                parts.insert(name.to_string(), value.into());
            }
        }
        if let Some(port) = uri.port {
            parts.insert("port".to_string(), i64::from(port).into());
        }
        if self.remove_if_successful && self.target.text != self.field.text {
            document.remove(&self.field)?;
        }
        document.set(&self.target, Value::Map(parts))?;
        Ok(Flow::Next)
    }
}
