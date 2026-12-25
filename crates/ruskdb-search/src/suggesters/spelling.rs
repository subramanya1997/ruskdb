//! Which words of an index a word may have been meant as.

use std::cmp::Ordering;

use ruskdb_common::{Error, Result, java_text};
use serde_json::Value;

use super::dictionary::{Dictionary, Near};
use super::likeness::Likeness;
use crate::request::parse::{float, int};

/// Which words get suggestions, and which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Only words that the index does not have.
    Missing,
    /// Words that more documents have than the one given.
    Popular,
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Order {
    Score,
    Frequency,
}

/// A word of the index that is like a given one.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Similar {
    pub text: String,
    pub score: f32,
    pub doc_freq: u64,
}

impl Similar {
    fn rank(&self) -> (f64, u64, &str) {
        (f64::from(self.score), self.doc_freq, &self.text)
    }
}

impl Order {
    /// Orders two words, each given by its score, how many documents hold it
    /// and its text, so that the best comes first.
    pub fn compare(self, a: (f64, u64, &str), b: (f64, u64, &str)) -> Ordering {
        let score = b.0.total_cmp(&a.0);
        let frequency = b.1.cmp(&a.1);
        let order = match self {
            Self::Score => score.then(frequency),
            Self::Frequency => frequency.then(score),
        };
        order.then_with(|| a.2.cmp(b.2))
    }
}

fn refuse<T>(reason: &str) -> Result<T> {
    Err(Error::invalid(reason))
}

#[derive(Debug, Clone)]
pub(super) struct Spelling {
    pub field: String,
    pub size: usize,
    pub order: Order,
    mode: Mode,
    likeness: Likeness,
    /// The least a word may be like the one given.
    accuracy: f32,
    edits: u8,
    /// How many letters at the start have to be the same.
    same: usize,
    /// Shorter words are left alone.
    shortest: usize,
    /// How many documents must have more than what is suggested, and may
    /// have what is corrected. Below 1, a share of all documents.
    rarest: f32,
    most_common: f32,
}

impl Default for Spelling {
    fn default() -> Self {
        Self {
            field: String::new(),
            size: 5,
            order: Order::Score,
            mode: Mode::Missing,
            likeness: Likeness::Edits,
            accuracy: 0.5,
            edits: 2,
            same: 1,
            shortest: 4,
            rarest: 0.0,
            most_common: 0.01,
        }
    }
}

impl Spelling {
    /// Takes an option, unless it is not one of these.
    pub fn set(&mut self, name: &str, value: &Value) -> Result<bool> {
        let least = |least: i64, reason: &str| match int(name, value)? {
            n if n >= least => Ok(n as usize),
            _ => refuse(reason),
        };
        let share = |what: &str| match float(name, value)? {
            n if n.is_nan() || n < 0.0 => refuse(&format!("{what} must be positive")),
            n if n >= 1.0 && n.fract() != 0.0 => {
                refuse(&format!("if {what} is greater than 1, it must not be a fraction"))
            }
            n => Ok(n),
        };
        let text = java_text(value);
        match name {
            "field" if text.is_empty() => return refuse("suggestion field name is empty"),
            "field" => self.field = text,
            "size" => self.size = least(1, "size must be positive")?,
            "suggest_mode" => {
                self.mode = match text.to_ascii_lowercase().as_str() {
                    "missing" => Mode::Missing,
                    "popular" => Mode::Popular,
                    "always" => Mode::Always,
                    _ => return refuse(&format!("Illegal suggest mode {text}")),
                }
            }
            "accuracy" => match float(name, value)? {
                n if (0.0..=1.0).contains(&n) => self.accuracy = n,
                _ => return refuse("accuracy must be between 0 and 1"),
            },
            "sort" => {
                self.order = match text.to_ascii_lowercase().as_str() {
                    "score" => Order::Score,
                    "frequency" => Order::Frequency,
                    _ => return refuse(&format!("Illegal suggest sort {text}")),
                }
            }
            "string_distance" => match Likeness::named(&text) {
                Some(likeness) => self.likeness = likeness,
                None => return refuse(&format!("Illegal distance option {text}")),
            },
            "max_edits" => match int(name, value)? {
                edits @ 1..=2 => self.edits = edits as u8,
                _ => return refuse("maxEdits must be between 1 and 2"),
            },
            "prefix_length" => self.same = least(0, "prefixLength must be positive")?,
            "min_word_length" => {
                self.shortest = least(1, "minWordLength must be greater or equal to 1")?;
            }
            // How many of the words near one to look at. All of them are.
            "max_inspections" => {
                least(0, "maxInspections must be positive")?;
            }
            "min_doc_freq" => self.rarest = share("minDocFreq")?,
            "max_term_freq" => self.most_common = share("maxTermFreq")?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The words that `word` may have been meant as, best first.
    pub fn similar(&self, dictionary: &Dictionary<'_>, word: &str) -> Result<Vec<Similar>> {
        if word.chars().count() < self.shortest {
            return Ok(Vec::new());
        }
        let docs = dictionary.docs as f32;
        let held = dictionary.doc_freq(word)?;
        let most = match self.most_common {
            share if share < 1.0 => (share * docs).ceil(),
            number => number,
        };
        if held as f32 > most || (self.mode == Mode::Missing && held > 0) {
            return Ok(Vec::new());
        }
        let more_than = match self.rarest {
            share if share < 1.0 => ((share * docs) as u64).saturating_sub(1),
            number => number as u64,
        };
        let more_than = if self.mode == Mode::Popular { more_than.max(held) } else { more_than };
        let near = dictionary.near(word, self.edits, self.same)?;
        // Words that also start with another letter are too far off.
        let starts_alike = |near: &Near| near.edits < 2 || near.text.chars().next() == word.chars().next();
        let near = near
            .into_iter()
            .filter(|near| near.doc_freq > more_than && near.text != word && starts_alike(near));
        let similar = near.map(|near| Similar {
            score: self.likeness.of(word, &near.text, near.edits),
            text: near.text,
            doc_freq: near.doc_freq,
        });
        let mut similar: Vec<Similar> = similar.filter(|near| near.score >= self.accuracy).collect();
        similar.sort_unstable_by(|a, b| self.order.compare(a.rank(), b.rank()));
        Ok(similar)
    }
}
