//! JSON text as a tree of what matters for reshaping a response: which
//! parts to keep, and how to lay them out. Scalars stay the text they are,
//! and the order of fields is kept.

use std::borrow::Cow;

/// Objects and lists nested deeper than this are taken as they are.
const MAX_DEPTH: usize = 100;

#[derive(Debug, PartialEq)]
pub(super) enum Node<'a> {
    /// Keys are JSON strings, quotes included.
    Object(Vec<(&'a str, Node<'a>)>),
    Array(Vec<Node<'a>>),
    Scalar(&'a str),
}

/// Reads `text`, which has to be valid JSON.
pub(super) fn parse(text: &str) -> Option<Node<'_>> {
    let mut parser = Parser { text, at: 0 };
    let node = parser.node(0)?;
    parser.space();
    (parser.at == text.len()).then_some(node)
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn space(&mut self) {
        while self.peek().is_some_and(|b| b.is_ascii_whitespace()) {
            self.at += 1;
        }
    }

    fn take(&mut self, wanted: u8) -> Option<()> {
        (self.peek()? == wanted).then(|| self.at += 1)
    }

    fn string(&mut self) -> Option<&'a str> {
        let start = self.at;
        self.take(b'"')?;
        loop {
            match self.peek()? {
                b'"' => break,
                b'\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
        self.at += 1;
        self.text.get(start..self.at)
    }

    /// Everything up to the end of the object or list that starts here.
    fn whole(&mut self) -> Option<&'a str> {
        let start = self.at;
        let mut open = 0usize;
        loop {
            match self.peek()? {
                b'"' => {
                    self.string()?;
                    continue;
                }
                b'{' | b'[' => open += 1,
                b'}' | b']' => open -= 1,
                _ => {}
            }
            self.at += 1;
            if open == 0 {
                return self.text.get(start..self.at);
            }
        }
    }

    fn node(&mut self, depth: usize) -> Option<Node<'a>> {
        self.space();
        match self.peek()? {
            b'{' | b'[' if depth == MAX_DEPTH => self.whole().map(Node::Scalar),
            b'{' => {
                self.at += 1;
                let mut fields = Vec::new();
                self.space();
                while self.peek()? != b'}' {
                    if !fields.is_empty() {
                        self.take(b',')?;
                        self.space();
                    }
                    let key = self.string()?;
                    self.space();
                    self.take(b':')?;
                    fields.push((key, self.node(depth + 1)?));
                    self.space();
                }
                self.at += 1;
                Some(Node::Object(fields))
            }
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                self.space();
                while self.peek()? != b']' {
                    if !items.is_empty() {
                        self.take(b',')?;
                    }
                    items.push(self.node(depth + 1)?);
                    self.space();
                }
                self.at += 1;
                Some(Node::Array(items))
            }
            b'"' => self.string().map(Node::Scalar),
            _ => {
                let start = self.at;
                while self.peek().is_some_and(|b| !b.is_ascii_whitespace() && !b",]}".contains(&b)) {
                    self.at += 1;
                }
                self.text.get(start..self.at).filter(|text| !text.is_empty()).map(Node::Scalar)
            }
        }
    }
}

/// The name a key stands for.
pub(super) fn name(key: &str) -> Cow<'_, str> {
    if key.contains('\\') {
        return Cow::Owned(serde_json::from_str(key).unwrap_or_default());
    }
    Cow::Borrowed(key.trim_matches('"'))
}

impl Node<'_> {
    fn is_empty(&self) -> bool {
        match self {
            Node::Object(fields) => fields.is_empty(),
            Node::Array(items) => items.is_empty(),
            Node::Scalar(_) => false,
        }
    }

    pub(super) fn compact(&self, out: &mut String) {
        match self {
            Node::Object(fields) => {
                out.push('{');
                for (i, (key, value)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(key);
                    out.push(':');
                    value.compact(out);
                }
                out.push('}');
            }
            Node::Array(items) => {
                out.push('[');
                for (i, value) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    value.compact(out);
                }
                out.push(']');
            }
            Node::Scalar(text) => out.push_str(text),
        }
    }

    pub(super) fn pretty(&self, out: &mut String, indent: usize) {
        let line = |out: &mut String, indent: usize| {
            out.push('\n');
            out.extend(std::iter::repeat_n("  ", indent));
        };
        match self {
            Node::Object(fields) if fields.is_empty() => out.push_str("{ }"),
            Node::Array(items) if items.is_empty() => out.push_str("[ ]"),
            Node::Object(fields) => {
                out.push('{');
                for (i, (key, value)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    line(out, indent + 1);
                    out.push_str(key);
                    out.push_str(" : ");
                    value.pretty(out, indent + 1);
                }
                line(out, indent);
                out.push('}');
            }
            Node::Array(items) => {
                out.push('[');
                for (i, value) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    line(out, indent + 1);
                    value.pretty(out, indent + 1);
                }
                line(out, indent);
                out.push(']');
            }
            Node::Scalar(text) => out.push_str(text),
        }
    }

    /// As YAML. `out` ends where the value is to start: after a key's colon
    /// or a list item's dash, or on a line of its own (`fresh`).
    pub(super) fn yaml(&self, out: &mut String, indent: usize, fresh: bool) {
        let start = |out: &mut String, first: bool| {
            if !(first && fresh) {
                out.push('\n');
                out.extend(std::iter::repeat_n(' ', indent));
            }
        };
        let after = |out: &mut String, value: &Node<'_>, indent: usize| {
            if matches!(value, Node::Scalar(_)) || value.is_empty() {
                out.push(' ');
            }
            value.yaml(out, indent, false);
        };
        match self {
            Node::Object(fields) if fields.is_empty() => out.push_str("{}"),
            Node::Array(items) if items.is_empty() => out.push_str("[]"),
            Node::Object(fields) => {
                for (i, (key, value)) in fields.iter().enumerate() {
                    start(out, i == 0);
                    let name = name(key);
                    out.push_str(if is_plain(&name) { &name } else { key });
                    out.push(':');
                    // A list is as far in as the key it belongs to.
                    let deeper = if matches!(value, Node::Array(_)) { indent } else { indent + 2 };
                    after(out, value, deeper);
                }
            }
            Node::Array(items) => {
                for (i, value) in items.iter().enumerate() {
                    start(out, i == 0);
                    out.push_str("- ");
                    value.yaml(out, indent + 2, true);
                }
            }
            // A JSON string is also a YAML one.
            Node::Scalar(text) => out.push_str(text),
        }
    }
}

/// Whether YAML takes `name` for text without quotes.
fn is_plain(name: &str) -> bool {
    const WORDS: &[&str] = &["y", "n", "yes", "no", "true", "false", "null", "on", "off"];
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        && !WORDS.iter().any(|word| name.eq_ignore_ascii_case(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = r#"{"b": [1, {"x":"a\"]"}], "a":{}, "no": null, "c":[[1.50,true],[]]}"#;

    #[test]
    fn json_comes_out_as_it_went_in() {
        let mut out = String::new();
        parse(TEXT).unwrap().compact(&mut out);
        assert_eq!(out, r#"{"b":[1,{"x":"a\"]"}],"a":{},"no":null,"c":[[1.50,true],[]]}"#);
        let mut pretty = String::new();
        parse(TEXT).unwrap().pretty(&mut pretty, 0);
        assert!(
            pretty.starts_with("{\n  \"b\" : [\n    1,\n    {\n      \"x\" : \"a\\\"]\"\n    }\n  ],"),
            "{pretty}"
        );
        let value = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert_eq!(value(&pretty), value(TEXT));
        let deep = format!("{}1{}", "[".repeat(5000), "]".repeat(5000));
        let mut out = String::new();
        parse(&deep).unwrap().compact(&mut out);
        assert_eq!(out, deep);
        for broken in ["", "{", "[1", "{\"a\"}", "1 2", "\"a", "{\"a\":\"\\"] {
            assert_eq!(parse(broken), None, "{broken}");
        }
    }

    #[test]
    fn yaml_layout() {
        let mut out = String::new();
        parse(TEXT).unwrap().yaml(&mut out, 0, true);
        assert_eq!(out, "b:\n- 1\n- x: \"a\\\"]\"\na: {}\n\"no\": null\nc:\n- - 1.50\n  - true\n- []");
    }
}
