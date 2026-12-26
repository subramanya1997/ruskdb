//! Tables for people at a terminal, or as JSON or YAML for programs.

use std::cmp::Ordering;
use std::fmt::Write;

use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Result};
use ruskdb_metastore::names::matches;
use serde_json::{Map, Value};

use crate::api::options::{Params, strict_flag};
use crate::units::{size_text, size_unit, time_text, time_unit};

/// Columns, or keys to sort by, that one request may name.
const MAX_NAMES: usize = 1000;

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub aliases: &'static str,
    pub about: &'static str,
    /// Whether it is there without being asked for.
    pub usual: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Empty,
    Text(String),
    Number(u64),
    /// In bytes.
    Size(u64),
    /// In milliseconds.
    Millis(u64),
}

impl From<&str> for Cell {
    fn from(text: &str) -> Self {
        Self::Text(text.to_string())
    }
}

impl From<String> for Cell {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<u64> for Cell {
    fn from(number: u64) -> Self {
        Self::Number(number)
    }
}

impl From<usize> for Cell {
    fn from(number: usize) -> Self {
        Self::Number(number as u64)
    }
}

impl<T: Into<Cell>> From<Option<T>> for Cell {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Empty, Into::into)
    }
}

impl Cell {
    fn is_number(&self) -> bool {
        !matches!(self, Self::Empty | Self::Text(_))
    }

    /// Nothing comes first.
    pub fn compare(&self, other: &Self) -> Ordering {
        let value = |cell: &Self| match cell {
            Self::Number(n) | Self::Size(n) | Self::Millis(n) => Some(*n),
            _ => None,
        };
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (Self::Empty, Self::Empty) => Ordering::Equal,
            (Self::Empty, _) => Ordering::Less,
            (_, Self::Empty) => Ordering::Greater,
            _ => match (value(self), value(other)) {
                (Some(a), Some(b)) => a.cmp(&b),
                (a, b) => a.is_none().cmp(&b.is_none()),
            },
        }
    }

    fn write(&self, units: &Units) -> Option<String> {
        Some(match self {
            Self::Empty => return None,
            Self::Text(text) => text.clone(),
            Self::Number(number) => number.to_string(),
            Self::Size(bytes) => match units.size {
                Some(unit) => (bytes / unit).to_string(),
                None => size_text(*bytes),
            },
            Self::Millis(millis) => {
                let nanos = u128::from(*millis) * 1_000_000;
                match units.time {
                    Some(unit) => (nanos / unit).to_string(),
                    None => time_text(nanos),
                }
            }
        })
    }
}

/// In which units sizes and times are written, if always in the same.
struct Units {
    size: Option<u64>,
    time: Option<u128>,
}

#[derive(Debug, Default)]
pub struct Table {
    pub columns: Vec<Column>,
    /// Each with a cell for every column.
    pub rows: Vec<Vec<Cell>>,
}

fn list<'a>(params: &'a Params, name: &str) -> Result<Vec<&'a str>> {
    let names: Vec<&str> = params.get(name).into_iter().flat_map(|names| names.split(',')).collect();
    match names.len() > MAX_NAMES {
        true => Err(Error::invalid(format!("[{name}] takes at most {MAX_NAMES} names"))),
        false => Ok(names.into_iter().map(str::trim).filter(|name| !name.is_empty()).collect()),
    }
}

impl Column {
    fn is_called(&self, name: &str) -> bool {
        self.name == name || self.aliases.split(',').any(|alias| !alias.is_empty() && alias == name)
    }
}

/// The columns, to be read instead of the table.
pub fn help(columns: &[Column]) -> Response {
    let cells: Vec<[String; 3]> =
        columns.iter().map(|c| [c.name.clone(), c.aliases.into(), c.about.into()]).collect();
    let width = |i: usize| cells.iter().map(|row| row[i].chars().count()).max().unwrap_or(0);
    let widths = [width(0), width(1), width(2)];
    let mut out = String::new();
    for [name, aliases, about] in &cells {
        let _ = writeln!(out, "{name:0$} | {aliases:1$} | {about:2$}", widths[0], widths[1], widths[2]);
    }
    text(out)
}

fn text(body: String) -> Response {
    ([(header::CONTENT_TYPE, "text/plain; charset=UTF-8")], body).into_response()
}

enum Format {
    Text,
    Json,
    Yaml,
}

impl Format {
    /// What the parameter says, or else the first type a client accepts that
    /// is one of these.
    fn read(params: &Params, headers: &HeaderMap) -> Result<Self> {
        match params.get("format").map(|format| format.to_ascii_lowercase()).as_deref() {
            Some("json" | "application/json") => return Ok(Self::Json),
            Some("yaml" | "application/yaml") => return Ok(Self::Yaml),
            Some(other @ ("cbor" | "smile")) => {
                return Err(Error::invalid(format!("[format={other}] is not supported yet")));
            }
            Some(_) => return Ok(Self::Text),
            None => {}
        }
        let accepted = headers.get(header::ACCEPT).and_then(|accept| accept.to_str().ok()).unwrap_or("");
        for kind in accepted.split(',') {
            let kind = kind.split(';').next().unwrap_or("").trim();
            match kind {
                "application/json" | "application/vnd.elasticsearch+json" => return Ok(Self::Json),
                "application/yaml" | "application/vnd.elasticsearch+yaml" => return Ok(Self::Yaml),
                "text/plain" | "text/html" => return Ok(Self::Text),
                _ => {}
            }
        }
        Ok(Self::Text)
    }
}

impl Table {
    /// The columns to show: the place of each, and what it is called there.
    fn shown(&self, params: &Params) -> Result<Vec<(usize, String)>> {
        let names = list(params, "h")?;
        if names.is_empty() {
            let usual = self.columns.iter().enumerate().filter(|(_, column)| column.usual);
            return Ok(usual.map(|(i, column)| (i, column.name.clone())).collect());
        }
        let mut shown: Vec<(usize, String)> = Vec::new();
        for name in names {
            if name.contains('*') {
                for (i, column) in self.columns.iter().enumerate() {
                    if matches(name, &column.name) && !shown.iter().any(|(_, known)| *known == column.name) {
                        shown.push((i, column.name.clone()));
                    }
                }
            } else if let Some(i) = self.columns.iter().position(|column| column.is_called(name))
                && !shown.iter().any(|(_, known)| known == name)
            {
                shown.push((i, name.to_string()));
            }
        }
        Ok(shown)
    }

    fn sort(&mut self, params: &Params) -> Result<()> {
        let mut keys = Vec::new();
        for key in list(params, "s")? {
            let (name, descending) = match key.rsplit_once(':') {
                Some((name, "desc")) => (name, true),
                Some((name, "asc")) => (name, false),
                _ => (key, false),
            };
            let Some(i) = self.columns.iter().position(|column| column.is_called(name)) else {
                return Err(Error::invalid(format!("Unable to sort by unknown sort key `{name}`")));
            };
            keys.push((i, descending));
        }
        self.rows.sort_by(|a, b| {
            let compare = |&(i, descending): &(usize, bool)| {
                let order = a[i].compare(&b[i]);
                if descending { order.reverse() } else { order }
            };
            keys.iter().map(compare).find(|order| order.is_ne()).unwrap_or(Ordering::Equal)
        });
        Ok(())
    }

    /// The table in the form that was asked for.
    pub fn respond(mut self, params: &Params, headers: &HeaderMap) -> Result<Response> {
        let titled = strict_flag(params, "v")?.unwrap_or(false);
        let format = Format::read(params, headers)?;
        self.sort(params)?;
        let shown = self.shown(params)?;
        let units = Units {
            size: params.get("bytes").and_then(|unit| size_unit(unit)),
            time: params.get("time").and_then(|unit| time_unit(unit)),
        };
        let rows = self.rows.iter().map(|row| shown.iter().map(|(i, _)| row[*i].write(&units)));
        Ok(match format {
            Format::Json => {
                let named = |row: Vec<Option<String>>| {
                    let cells = shown.iter().map(|(_, name)| name.clone()).zip(row);
                    let cells = cells.map(|(name, cell)| (name, cell.map_or(Value::Null, Value::String)));
                    Value::Object(cells.collect::<Map<_, _>>())
                };
                axum::Json(rows.map(|row| named(row.collect())).collect::<Vec<_>>()).into_response()
            }
            Format::Yaml => {
                let mut out = String::from("---\n");
                for row in rows {
                    for (i, ((_, name), cell)) in shown.iter().zip(row).enumerate() {
                        // A string in JSON is one in YAML.
                        let cell = cell.map_or(Value::Null, Value::String);
                        let _ = writeln!(out, "{} {name}: {cell}", if i == 0 { "-" } else { " " });
                    }
                }
                if self.rows.is_empty() {
                    out.push_str("[]\n");
                }
                ([(header::CONTENT_TYPE, "application/yaml")], out).into_response()
            }
            Format::Text => {
                let rows = rows.map(|row| row.map(Option::unwrap_or_default).collect()).collect();
                text(self.align(&shown, rows, titled))
            }
        })
    }

    /// Numbers to the right, everything else to the left.
    fn align(&self, shown: &[(usize, String)], rows: Vec<Vec<String>>, titled: bool) -> String {
        let titles: Vec<String> = shown.iter().map(|(_, name)| name.clone()).collect();
        let mut out = String::new();
        let to_right: Vec<bool> =
            shown.iter().map(|(i, _)| self.rows.iter().any(|row| row[*i].is_number())).collect();
        let lines: Vec<Vec<String>> = titled.then_some(titles).into_iter().chain(rows).collect();
        let widths: Vec<usize> = (0..shown.len())
            .map(|i| lines.iter().map(|line| line[i].chars().count()).max().unwrap_or(0))
            .collect();
        for line in &lines {
            for (i, cell) in line.iter().enumerate() {
                let (width, last) = (widths[i], i + 1 == line.len());
                let _ = match to_right[i] {
                    true => write!(out, "{cell:>width$}"),
                    false if last => write!(out, "{cell}"),
                    false => write!(out, "{cell:width$}"),
                };
                if !last {
                    out.push(' ');
                }
            }
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Table {
        let column =
            |name: &str, aliases, usual| Column { name: name.into(), aliases, about: "about it", usual };
        Table {
            columns: vec![
                column("index", "i,idx", true),
                column("store.size", "ss", true),
                column("store.time", "st", false),
                column("rep", "", true),
            ],
            rows: vec![
                vec!["b".into(), Cell::Size(2048), Cell::Millis(1500), Cell::Empty],
                vec!["long".into(), Cell::Size(100), Cell::Millis(20), "x".into()],
            ],
        }
    }

    async fn shown(params: &[(&str, &str)], accept: &str) -> String {
        let params = params.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
        let headers = HeaderMap::from_iter([(header::ACCEPT, accept.parse().unwrap())]);
        let response = match table().respond(&params, &headers) {
            Ok(response) => response,
            Err(error) => return error.to_string(),
        };
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn as_text() {
        assert_eq!(shown(&[], "*/*").await, "b     2kb \nlong 100b x\n");
        assert_eq!(
            shown(&[("v", "true")], "").await,
            "index store.size rep\nb            2kb \nlong        100b x\n"
        );
        assert_eq!(
            shown(&[("h", "st,nope,i,store*"), ("s", "ss")], "").await,
            "20ms long 100b 20ms\n1.5s b     2kb 1.5s\n"
        );
        assert_eq!(
            shown(&[("h", "ss,st"), ("bytes", "b"), ("time", "ms")], "").await,
            "2048 1500\n 100   20\n"
        );
        assert_eq!(shown(&[("h", "i"), ("s", "rep:desc")], "").await, "long\nb\n");
        assert!(shown(&[("s", "nope")], "").await.contains("unknown sort key `nope`"));
        assert!(shown(&[("v", "maybe")], "").await.contains("Could not convert"));
        assert!(shown(&[("h", &"i,".repeat(2000))], "").await.contains("at most"));
    }

    #[tokio::test]
    async fn for_programs() {
        let json = r#"[{"i":"b","rep":null},{"i":"long","rep":"x"}]"#;
        assert_eq!(shown(&[("h", "i,rep"), ("format", "json")], "*/*").await, json);
        assert_eq!(shown(&[("h", "i,rep"), ("format", "JSON")], "").await, json);
        assert_eq!(shown(&[("h", "i,rep")], "text/x, application/json").await, json);
        let yaml = "---\n- i: \"b\"\n  rep: null\n- i: \"long\"\n  rep: \"x\"\n";
        assert_eq!(shown(&[("h", "i,rep"), ("format", "yaml")], "application/json").await, yaml);
        assert!(shown(&[("format", "smile")], "").await.contains("not supported"));
    }
}
