//! Accented and otherwise decorated letters to their plain ASCII form, by
//! Lucene's table.

use std::collections::HashMap;
use std::sync::LazyLock;

/// One line for each replacement, followed by the characters it is for.
static TABLE: LazyLock<HashMap<char, &'static str>> = LazyLock::new(|| {
    let lines = include_str!("../data/ascii-folding.txt").lines();
    let pairs = lines.filter_map(|line| line.split_once(' '));
    pairs.flat_map(|(plain, chars)| chars.chars().map(move |c| (c, plain))).collect()
});

pub(crate) fn ascii(text: &mut String) {
    if text.is_ascii() {
        return;
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match TABLE.get(&c) {
            Some(plain) if !c.is_ascii() => out.push_str(plain),
            _ => out.push(c),
        }
    }
    *text = out;
}
