//! `include` and `exclude`: which values get a bucket.

use std::collections::HashSet;

use ruskdb_common::{Result, java_text};
use ruskdb_split::parse_ip;
use serde_json::Value;
use tantivy_fst::Automaton;

use crate::aggs::column::Column;
use crate::aggs::options::{Options, no_number, refused, token};
use crate::aggs::source::parse_number;
use crate::aggs::tree::Segment;
use crate::aggs::value::{Format, Held, Key, NumberSet};
use crate::query::automaton::{Effort, Matcher};
use crate::query::regexp::{self, Flags};

#[derive(Debug, Clone)]
enum Rule {
    Pattern(String),
    Values(Vec<Value>),
}

/// Values one list may have.
const MAX_VALUES: usize = 65_536;

#[derive(Debug, Clone, Default)]
pub(crate) struct Filter {
    include: Option<Rule>,
    exclude: Option<Rule>,
    /// Which part of how many.
    part: Option<(i64, i64)>,
}

/// The raw values of a segment that are let through.
pub(crate) enum Allowed {
    All,
    /// A bit for each code.
    Codes(Vec<u64>),
    Only(NumberSet<u64>),
    AllBut(NumberSet<u64>),
    /// Those of these that are not of those.
    Between(NumberSet<u64>, NumberSet<u64>),
    /// Those less than this.
    Below(u64),
    Part {
        held: Held,
        part: i64,
        parts: i64,
    },
}

impl Allowed {
    #[inline(always)]
    pub fn has(&self, raw: u64) -> bool {
        match self {
            Allowed::All => true,
            Allowed::Codes(bits) => {
                bits.get((raw / 64) as usize).is_some_and(|word| word >> (raw % 64) & 1 == 1)
            }
            Allowed::Only(set) => set.contains(&raw),
            Allowed::AllBut(set) => !set.contains(&raw),
            Allowed::Between(only, but) => only.contains(&raw) && !but.contains(&raw),
            Allowed::Below(end) => raw < *end,
            Allowed::Part { held, part, parts } => {
                let bits = match held {
                    Held::Double => f64::to_bits(held.number(raw)) as i64,
                    held => held.whole(raw),
                };
                spread(bits).rem_euclid(*parts) == *part
            }
        }
    }
}

/// The hash Elasticsearch divides numbers into parts with.
fn spread(number: i64) -> i64 {
    let mut z = number as u64;
    z = (z ^ (z >> 32)).wrapping_mul(0x4cd6_944c_5cc2_0b6d);
    z = (z ^ (z >> 29)).wrapping_mul(0xfc12_c5b1_9d32_59e9);
    (z ^ (z >> 32)) as i64
}

/// The same for strings: MurmurHash3, 32 bits.
fn murmur(bytes: &[u8]) -> i32 {
    let scramble = |k: u32| k.wrapping_mul(0xcc9e_2d51).rotate_left(15).wrapping_mul(0x1b87_3593);
    let mut hash = 31u32;
    let (chunks, rest) = bytes.as_chunks::<4>();
    for chunk in chunks {
        hash = (hash ^ scramble(u32::from_le_bytes(*chunk)))
            .rotate_left(13)
            .wrapping_mul(5)
            .wrapping_add(0xe654_6b64);
    }
    if !rest.is_empty() {
        let mut last = [0u8; 4];
        last[..rest.len()].copy_from_slice(rest);
        hash ^= scramble(u32::from_le_bytes(last));
    }
    hash ^= bytes.len() as u32;
    hash = (hash ^ (hash >> 16)).wrapping_mul(0x85eb_ca6b);
    hash = (hash ^ (hash >> 13)).wrapping_mul(0xc2b2_ae35);
    (hash ^ (hash >> 16)) as i32
}

/// Letters a pattern may have, and states the machine for it.
const MAX_PATTERN: usize = 1000;
const MAX_STATES: u32 = 10_000;

fn compile(pattern: &str) -> Result<Matcher> {
    let length = pattern.chars().count();
    if length > MAX_PATTERN {
        return Err(refused(format!(
            "The length of regex [{length}] used in the request has exceeded the allowed maximum of [{MAX_PATTERN}]"
        )));
    }
    regexp::compile(pattern, Flags::ALL, false, &mut Effort::new(MAX_STATES)).map_err(refused)
}

fn matches(pattern: &Matcher, text: &[u8]) -> bool {
    let end = text.iter().fold(pattern.start(), |state, byte| pattern.accept(&state, *byte));
    pattern.is_match(&end)
}

impl Filter {
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        let mut filter = Self::default();
        let rule = |key: &'static str, value: &Value| -> Result<Rule> {
            match value {
                Value::String(pattern) => {
                    compile(pattern).map_err(|e| options.failed(key, e))?;
                    Ok(Rule::Pattern(pattern.clone()))
                }
                Value::Array(values) if values.len() > MAX_VALUES => {
                    Err(refused(format!("[{key}] takes up to [{MAX_VALUES}] values")))
                }
                Value::Array(values) => Ok(Rule::Values(values.clone())),
                other => Err(ruskdb_common::Problem::bad(
                    "x_content_parse_exception",
                    format!("[{}] {key} doesn't support values of type: {}", options.kind(), token(other)),
                )
                .into()),
            }
        };
        match options.get("include") {
            None => {}
            Some(Value::Object(part)) => {
                let inner = Options::new("include", part);
                let missing = |key: &str| {
                    options.failed(
                        "include",
                        refused(format!("Missing [{key}] parameter for partition-based include")),
                    )
                };
                let part = inner.whole("partition")?.ok_or_else(|| missing("partition"))?;
                let parts = inner.whole("num_partitions")?.ok_or_else(|| missing("num_partitions"))?;
                inner.done()?;
                if part < 0 || part >= parts {
                    let reason = format!("Partition must be >=0 and < numPartition which is {parts}");
                    return Err(options.failed("include", refused(reason)));
                }
                filter.part = Some((part, parts));
            }
            Some(value) => filter.include = Some(rule("include", value)?),
        }
        if let Some(value) = options.get("exclude") {
            if filter.part.is_some() {
                let reason = "Cannot specify any excludes when using a partition-based include";
                return Err(options.failed("exclude", refused(reason)));
            }
            filter.exclude = Some(rule("exclude", value)?);
        }
        Ok(filter)
    }

    pub fn is_none(&self) -> bool {
        self.include.is_none() && self.exclude.is_none() && self.part.is_none()
    }

    /// Checks it against the kind of values. `name` is the aggregation's.
    pub fn check(&self, name: &str, held: Held, format: &Format) -> Result<()> {
        let patterns = [&self.include, &self.exclude].into_iter().flatten();
        if held != Held::Word && patterns.clone().any(|rule| matches!(rule, Rule::Pattern(_))) {
            let list = if held == Held::Address {
                "Use an array of values for include/exclude clauses"
            } else {
                "Use an array of numeric values for include/exclude clauses used to filter numeric fields"
            };
            return Err(refused(format!(
                "Aggregation [{name}] cannot support regular expression style include/exclude settings as they can \
                 only be applied to string fields. {list}"
            )));
        }
        for rule in patterns {
            if let (Rule::Values(values), false) = (rule, matches!(held, Held::Word)) {
                self.raws(values, held, format, &|_| None)?;
            }
        }
        Ok(())
    }

    /// The raw values these stand for. Those that nothing can have are left
    /// out.
    fn raws(
        &self,
        values: &[Value],
        held: Held,
        format: &Format,
        address: &dyn Fn(u128) -> Option<u64>,
    ) -> Result<NumberSet<u64>> {
        let mut raws = NumberSet::default();
        for value in values {
            let text;
            let value = match format {
                // Here 1 does not stand for `true`.
                Format::Boolean => {
                    text = Value::String(java_text(value));
                    &text
                }
                _ => value,
            };
            let raw = match held {
                Held::Address => {
                    let text = java_text(value);
                    let ip = parse_ip(&text)
                        .ok_or_else(|| refused(format!("'{text}' is not an IP string literal.")))?;
                    address(ip.into())
                }
                Held::Unsigned if value.is_u64() => value.as_u64(),
                Held::Long if value.is_i64() => value.as_i64().map(tantivy::i64_to_u64),
                Held::Word => return Err(no_number(value)),
                held => held.raw(parse_number(value, format)?),
            };
            raws.extend(raw);
        }
        Ok(raws)
    }

    /// Finds out what it lets through in a segment.
    pub fn allowed(&self, column: &Column, format: &Format, segment: &Segment<'_>) -> Result<Allowed> {
        if self.is_none() {
            return Ok(Allowed::All);
        }
        if column.held() == Held::Word {
            return self.allowed_words(column);
        }
        if let Some((part, parts)) = self.part {
            if column.held() == Held::Address {
                let docs = segment.reader.max_doc();
                let (codes, _lease) = column.occurring(docs, segment.budget, |code| code)?;
                let is_in = |key: &Key| match key {
                    Key::Address(ip) => i64::from(murmur(&ip.to_be_bytes())).rem_euclid(parts) == part,
                    _ => false,
                };
                let with_keys = codes.iter().zip(column.keys(&codes)?);
                return Ok(Allowed::Only(
                    with_keys.filter(|(_, key)| is_in(key)).map(|(code, _)| *code).collect(),
                ));
            }
            return Ok(Allowed::Part { held: column.held(), part, parts });
        }
        let address = |ip: u128| {
            let (code, exact) = column.code_of_address(ip);
            exact.then_some(code)
        };
        let raws = |rule: &Option<Rule>| match rule {
            Some(Rule::Values(values)) => self.raws(values, column.held(), format, &address).map(Some),
            _ => Ok(None),
        };
        Ok(match (raws(&self.include)?, raws(&self.exclude)?) {
            (Some(only), None) => Allowed::Only(only),
            (Some(only), Some(but)) => Allowed::Between(only, but),
            (None, but) => Allowed::AllBut(but.unwrap_or_default()),
        })
    }

    fn allowed_words(&self, column: &Column) -> Result<Allowed> {
        let codes = column.codes().unwrap_or(0);
        let mut bits = if self.include.is_some() { Bits::none(codes) } else { Bits::all(codes) };
        if let Some((part, parts)) = self.part {
            bits = Bits::none(codes);
            if let Some(words) = column.words() {
                words.all(|code, word| {
                    if i64::from(murmur(word)).rem_euclid(parts) == part {
                        bits.set(column.code_of_ord(code), true);
                    }
                })?;
            }
        }
        for (rule, on) in [(&self.include, true), (&self.exclude, false)] {
            let Some(words) = column.words() else { continue };
            match rule {
                None => {}
                Some(Rule::Values(values)) => {
                    for value in values {
                        if let (code, true) = column.code_of_word(&java_text(value))? {
                            bits.set(code, on);
                        }
                    }
                }
                Some(Rule::Pattern(pattern)) => {
                    let pattern = compile(pattern)?;
                    words.fitting(&pattern, |code| bits.set(column.code_of_ord(code), on))?;
                }
            }
        }
        if let Some((code, Key::Text(word))) = column.foreign() {
            bits.set(*code, self.words()?.has(word));
        }
        Ok(Allowed::Codes(bits.0))
    }

    /// What tells of single words whether they are let through.
    pub fn words(&self) -> Result<Words> {
        let test = |rule: &Option<Rule>| -> Result<Option<Test>> {
            Ok(match rule {
                None => None,
                Some(Rule::Values(values)) => Some(Test::Values(values.iter().map(java_text).collect())),
                Some(Rule::Pattern(pattern)) => Some(Test::Pattern(compile(pattern)?)),
            })
        };
        Ok(Words { include: test(&self.include)?, exclude: test(&self.exclude)?, part: self.part })
    }
}

/// See [`Filter::words`].
pub(crate) struct Words {
    include: Option<Test>,
    exclude: Option<Test>,
    part: Option<(i64, i64)>,
}

enum Test {
    Pattern(Matcher),
    Values(HashSet<String>),
}

impl Test {
    fn has(&self, word: &str) -> bool {
        match self {
            Test::Pattern(pattern) => matches(pattern, word.as_bytes()),
            Test::Values(values) => values.contains(word),
        }
    }
}

impl Words {
    pub fn has(&self, word: &str) -> bool {
        if let Some((part, parts)) = self.part {
            return i64::from(murmur(word.as_bytes())).rem_euclid(parts) == part;
        }
        self.include.as_ref().is_none_or(|test| test.has(word))
            && !self.exclude.as_ref().is_some_and(|test| test.has(word))
    }
}

struct Bits(Vec<u64>);

impl Bits {
    fn none(count: u64) -> Self {
        Self(vec![0; count.div_ceil(64) as usize])
    }

    fn all(count: u64) -> Self {
        Self(vec![u64::MAX; count.div_ceil(64) as usize])
    }

    fn set(&mut self, at: u64, on: bool) {
        let Some(word) = self.0.get_mut((at / 64) as usize) else { return };
        match on {
            true => *word |= 1 << (at % 64),
            false => *word &= !(1 << (at % 64)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Elasticsearch puts into which part.
    #[test]
    fn parts_are_those_of_elasticsearch() {
        let numbers = |part: i64| (1..=12).filter(|n| spread(*n).rem_euclid(3) == part).collect::<Vec<_>>();
        assert_eq!(numbers(0), [5, 6]);
        assert_eq!(numbers(1), [3, 9, 10, 11, 12]);
        let words = |part: i64| {
            let of = |n: &i32| i64::from(murmur(format!("term{n}").as_bytes())).rem_euclid(3) == part;
            (1..=12).filter(of).collect::<Vec<_>>()
        };
        assert_eq!(words(0), [1, 9, 10, 11]);
        assert_eq!(words(1), [6, 7]);
    }

    #[test]
    fn words_are_let_through_as_a_whole() {
        let json = serde_json::json!({ "include": "ap.*|b", "exclude": ["apple"] });
        let options = Options::new("terms", json.as_object().unwrap());
        let filter = Filter::parse(&options).unwrap();
        for (word, through) in [("ape", true), ("apple", false), ("b", true), ("bc", false), ("map", false)] {
            assert_eq!(filter.words().unwrap().has(word), through, "{word}");
        }
    }
}
