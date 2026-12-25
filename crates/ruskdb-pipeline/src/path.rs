//! The names of fields, as processors have them: `a.b`, `list.0.name`,
//! `_ingest.timestamp`, `_source.a`.

use crate::error::{Result, illegal};
use crate::value::DEEP;

/// How dots in the name of a field are read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Access {
    /// Every dot leads into an object or a list.
    #[default]
    Classic,
    /// A dot may also be part of a key. Lists have no fields.
    Flexible,
}

#[derive(Debug, Clone)]
pub struct Path {
    /// As it was given, for messages.
    pub text: String,
    /// Whether it is for the metadata of the run instead of the document.
    pub ingest: bool,
    /// Where the parts start and end in `text`.
    parts: Vec<(u32, u32)>,
}

impl Path {
    pub fn new(text: &str) -> Result<Path> {
        if text.is_empty() {
            return Err(illegal("path cannot be null nor empty"));
        }
        let (ingest, skipped) = match text {
            _ if text.starts_with("_ingest.") => (true, "_ingest.".len()),
            _ if text.starts_with("_source.") => (false, "_source.".len()),
            _ => (false, 0),
        };
        let mut parts = Vec::new();
        let end = skipped + text[skipped..].trim_end_matches('.').len();
        let mut from = skipped;
        for part in text[skipped..end].split('.') {
            if part.is_empty() {
                return Err(illegal(format!("path [{text}] is not valid")));
            }
            parts.push((from as u32, (from + part.len()) as u32));
            from += part.len() + 1;
        }
        if parts.len() >= DEEP {
            return Err(illegal(format!("path [{}...] has more than {DEEP} parts", &text[..start_of(text)])));
        }
        Ok(Path { text: text.to_string(), ingest, parts })
    }

    pub fn len(&self) -> usize {
        self.parts.len()
    }

    pub fn part(&self, at: usize) -> &str {
        self.joined(at, at)
    }

    /// The parts from one to another, with the dots between them.
    pub fn joined(&self, from: usize, to: usize) -> &str {
        &self.text[self.parts[from].0 as usize..self.parts[to].1 as usize]
    }

    pub fn rest(&self, from: usize) -> &str {
        self.joined(from, self.len() - 1)
    }

    /// The key at which an object goes on with the path, and the part behind
    /// it, or none if there is no such key.
    pub fn next_key(&self, from: usize, access: Access, has: impl Fn(&str) -> bool) -> Option<(&str, usize)> {
        let last = match access {
            Access::Classic => from,
            Access::Flexible => self.len() - 1,
        };
        (from..=last).map(|to| (self.joined(from, to), to + 1)).find(|(key, _)| has(key))
    }

    /// What is missing when no key is found.
    pub fn missing(&self, from: usize, access: Access) -> &str {
        match access {
            Access::Classic => self.part(from),
            Access::Flexible => self.rest(from),
        }
    }

    /// The path without what comes after its first parts.
    pub fn until(&self, end: usize) -> Path {
        let parts = self.parts[..end].to_vec();
        let text = self.text[..parts.last().map_or(0, |part| part.1 as usize)].to_string();
        Path { text, ingest: self.ingest, parts }
    }
}

/// Enough of a long text to know it by.
fn start_of(text: &str) -> usize {
    text.char_indices().map(|(at, _)| at).take_while(|at| *at <= 100).last().unwrap_or(0)
}
