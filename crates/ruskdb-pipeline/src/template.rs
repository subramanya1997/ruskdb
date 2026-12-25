//! Texts and values of a configuration that take in parts of the document.

use std::borrow::Cow;

use ruskdb_common::Problem;
use ruskdb_script::{Escape, Template};

use crate::document::Document;
use crate::error::Result;
use crate::path::Path;
use crate::value::{Map, Value, escape};

/// A text, or a Mustache template for one.
#[derive(Debug)]
pub enum Text {
    Plain(String),
    /// A template of nothing but text and names, which needs no copy of the
    /// document to be filled in.
    Simple(Vec<Part>, Escape),
    Full(Template),
}

#[derive(Debug)]
pub enum Part {
    Text(String),
    Name { name: String, escaped: bool },
}

impl Text {
    pub fn new(source: &str, escape: Escape) -> Result<Text> {
        if !source.contains("{{") {
            return Ok(Text::Plain(source.to_string()));
        }
        let template = Template::compile(source, escape).map_err(Problem::from)?;
        Ok(match (escape, simple(source)) {
            (Escape::Url, _) | (_, None) => Text::Full(template),
            (_, Some(parts)) => Text::Simple(parts, escape),
        })
    }

    pub fn is_template(&self) -> bool {
        !matches!(self, Text::Plain(_))
    }

    pub fn render(&self, document: &Document) -> Result<String> {
        match self {
            Text::Plain(text) => Ok(text.clone()),
            Text::Simple(parts, how) => {
                let mut out = String::new();
                for part in parts {
                    match part {
                        Part::Text(text) => out.push_str(text),
                        Part::Name { name, escaped } => match find(document, name).as_deref() {
                            Some(Value::Str(text)) if *escaped && *how == Escape::Json => {
                                escape(text, &mut out)
                            }
                            Some(value) if *escaped && *how == Escape::Json => {
                                escape(&shown(value), &mut out)
                            }
                            Some(value) => out.push_str(&shown(value)),
                            None => {}
                        },
                    }
                }
                Ok(out)
            }
            Text::Full(template) => {
                let model = model(document);
                template.render(&model).map_err(Problem::from)
            }
        }
    }
}

/// Everything a template can refer to.
fn model(document: &Document) -> serde_json::Value {
    let whole: serde_json::Value = serde_json::from_str(&document.whole()).unwrap_or_default();
    let ingest = serde_json::from_str(&Value::Map(document.ingest.clone()).to_json()).unwrap_or_default();
    let mut model = whole.clone();
    if let serde_json::Value::Object(members) = &mut model {
        members.insert("_source".into(), whole);
        members.insert("_ingest".into(), ingest);
    }
    model
}

/// The parts of a template that has only names in it, or none if there is
/// more to it.
fn simple(source: &str) -> Option<Vec<Part>> {
    let mut parts = Vec::new();
    let mut rest = source;
    while let Some(at) = rest.find("{{") {
        if at > 0 {
            parts.push(Part::Text(rest[..at].to_string()));
        }
        rest = &rest[at + 2..];
        let (close, skip, escaped) = match rest.as_bytes().first()? {
            b'{' => ("}}}", 1, false),
            b'&' => ("}}", 1, false),
            _ => ("}}", 0, true),
        };
        let end = rest.find(close)?;
        let name = rest[skip..end].trim();
        let is_plain = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '@' | '.' | ':');
        let is_whole = name == "_source" || name == "_ingest";
        if !name.chars().all(is_plain) || name.trim_matches('.').is_empty() || is_whole {
            return None;
        }
        parts.push(Part::Name { name: name.to_string(), escaped });
        rest = &rest[end + close.len()..];
    }
    if !rest.is_empty() {
        parts.push(Part::Text(rest.to_string()));
    }
    Some(parts)
}

/// What a name in a template stands for: a key as it is, or a path.
fn find<'a>(document: &'a Document, name: &str) -> Option<Cow<'a, Value>> {
    let top = |key: &str| document.meta().get(key).or_else(|| document.source().get(key));
    if let Some(value) = top(name) {
        return Some(Cow::Borrowed(value));
    }
    let (first, rest) = name.split_once('.')?;
    let below = |value: Option<&'a Value>, rest: &str| {
        let mut parts = rest.split('.');
        let mut value = value?;
        while let Some(part) = parts.next() {
            value = match value {
                Value::Map(map) => map.get(part)?,
                Value::List(items) if part == "size" => {
                    let size = Value::from(items.len() as i64);
                    return parts.next().is_none().then_some(Cow::Owned(size));
                }
                Value::List(items) => items.get(part.parse::<u32>().ok()? as usize)?,
                _ => return None,
            }
        }
        Some(Cow::Borrowed(value))
    };
    match first {
        "_ingest" | "_source" => {
            let (key, rest) = rest.split_once('.').map_or((rest, None), |(key, rest)| (key, Some(rest)));
            let value = if first == "_ingest" { document.ingest.get(key) } else { top(key) };
            match rest {
                Some(rest) => below(value, rest),
                None => value.map(Cow::Borrowed),
            }
        }
        _ => below(top(first), rest),
    }
}

/// Lists look like maps by position, though not those inside others.
fn shown(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::List(items) => {
            let items = items.iter().enumerate().map(|(at, item)| format!("{at}={}", item.show()));
            format!("{{{}}}", items.collect::<Vec<_>>().join(", "))
        }
        other => other.show(),
    }
}

/// The name of a field, which may depend on the document.
#[derive(Debug)]
pub enum Field {
    Fixed(Path),
    /// The text was not a path, which is said when it is used.
    Broken(Problem),
    Template(Text),
}

impl Field {
    pub fn new(name: &str) -> Result<Field> {
        Ok(match Text::new(name, Escape::Json)? {
            Text::Plain(name) => Self::plain(&name),
            template => Field::Template(template),
        })
    }

    pub fn plain(name: &str) -> Field {
        Path::new(name).map_or_else(Field::Broken, Field::Fixed)
    }

    pub fn path(&self, document: &Document) -> Result<Cow<'_, Path>> {
        match self {
            Field::Fixed(path) => Ok(Cow::Borrowed(path)),
            Field::Broken(why) => Err(why.clone()),
            Field::Template(name) => Path::new(&name.render(document)?).map(Cow::Owned),
        }
    }

    /// The same, or none if a template says nothing.
    pub fn path_if_any(&self, document: &Document) -> Result<Option<Cow<'_, Path>>> {
        match self {
            Field::Template(name) => match name.render(document)?.as_str() {
                "" => Ok(None),
                name => Path::new(name).map(|path| Some(Cow::Owned(path))),
            },
            _ => self.path(document).map(Some),
        }
    }
}

/// A value to write, with templates in any of its texts and keys.
#[derive(Debug)]
pub enum Source {
    Fixed(Value),
    Text(Text),
    List(Vec<Source>),
    Map(Vec<(Text, Source)>),
}

impl Source {
    pub fn new(value: &Value, how: Escape) -> Result<Source> {
        Ok(match value {
            Value::Str(text) => match Text::new(text, how)? {
                Text::Plain(text) => Source::Fixed(Value::Str(text)),
                template => Source::Text(template),
            },
            Value::List(items) => {
                let items = items.iter().map(|item| Self::new(item, how)).collect::<Result<Vec<_>>>()?;
                match items.iter().all(|item| matches!(item, Source::Fixed(_))) {
                    true => Source::Fixed(value.clone()),
                    false => Source::List(items),
                }
            }
            Value::Map(members) => {
                let read =
                    |(key, value): (&String, &Value)| Ok((Text::new(key, how)?, Self::new(value, how)?));
                let members = members.iter().map(read).collect::<Result<Vec<_>>>()?;
                let is_fixed =
                    |(key, value): &(Text, Source)| !key.is_template() && matches!(value, Source::Fixed(_));
                match members.iter().all(is_fixed) {
                    true => Source::Fixed(value.clone()),
                    false => Source::Map(members),
                }
            }
            other => Source::Fixed(other.clone()),
        })
    }

    pub fn value(&self, document: &Document) -> Result<Value> {
        Ok(match self {
            Source::Fixed(value) => value.clone(),
            Source::Text(text) => Value::Str(text.render(document)?),
            Source::List(items) => {
                Value::List(items.iter().map(|item| item.value(document)).collect::<Result<_>>()?)
            }
            Source::Map(members) => {
                let mut map = Map::new();
                for (key, value) in members {
                    map.insert(key.render(document)?, value.value(document)?);
                }
                Value::Map(map)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::read;

    /// The short way has to say what a Mustache engine says.
    #[test]
    fn simple_templates_are_no_different() {
        let source =
            r#"{"a.b":1,"a":{"b":2,"c":{"d":[1,"x",{"y":null}]}},"q":"\"\n","n":null,"f":1e20,"_x":7}"#;
        let Value::Map(source) = read(source).unwrap() else { panic!() };
        let mut document = Document::new("i", Some("1"), source).unwrap();
        document.ingest.insert("timestamp".into(), "now".into());
        for name in [
            "a.b",
            "a",
            "a.c.d",
            "a.c.d.1",
            "a.c.d.7",
            "a.c.d.2.y",
            "a.c.d.2",
            "a.c.d.size",
            "a.c.d.size.x",
            "a.size",
            "q.size",
            "_source.a.c.d.size",
            "q",
            "n",
            "f",
            "_x",
            "_index",
            "_ingest.timestamp",
            "_source.a.b",
            "_source.a.c",
            "_source.q",
            "zz",
            "zz.y",
            "q.y",
            "_routing",
        ] {
            for source in
                [format!("<{{{{{name}}}}}>"), format!("{{{{{{ {name} }}}}}}"), format!("{{{{&{name}}}}}|")]
            {
                let short = Text::new(&source, Escape::Json).unwrap();
                assert!(matches!(short, Text::Simple(..)), "{source}");
                let full = Text::Full(Template::compile(&source, Escape::Json).unwrap());
                if name == "a.c" {
                    continue;
                }
                assert_eq!(short.render(&document).unwrap(), full.render(&document).unwrap(), "{source}");
            }
        }
        for source in ["{{#a}}{{b}}{{/a}}", "{{=<% %>=}}<%a%>", "{{! no }}", "{{.}}"] {
            assert!(!matches!(Text::new(source, Escape::Json).unwrap(), Text::Simple(..)), "{source}");
        }
        assert!(Text::new("{{a", Escape::Json).is_err());
    }
}
