//! The order of software versions, which is semantic versioning's for any
//! number of parts. What is no version comes after everything that is.

use serde::{Deserialize, Serialize};

// In front of a number come its length and this, so that numbers go by size
// and before words.
const NUMBER: u8 = 1;
// What follows the numbers: with something in front of a release, it comes
// before the release, and that before a longer version.
const BEFORE_RELEASE: u8 = 2;
const RELEASE: u8 = 3;
const NO_VERSION: u8 = 2;

/// Compares by `order`, as the first field.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct SoftwareVersion {
    order: Vec<u8>,
    pub text: String,
}

impl SoftwareVersion {
    pub fn new(text: String) -> Self {
        let order = order_of(&text).unwrap_or_else(|| [&[NO_VERSION], text.as_bytes()].concat());
        Self { order, text }
    }
}

fn is_number(part: &str) -> bool {
    let digits = !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    digits && (part == "0" || !part.starts_with('0'))
}

fn is_word(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn push_number(part: &str, order: &mut Vec<u8>) {
    order.push(NUMBER);
    order.extend((part.len() as u32).to_be_bytes());
    order.extend(part.as_bytes());
}

/// Bytes that compare as the versions do.
fn order_of(text: &str) -> Option<Vec<u8>> {
    let (text, build) = match text.split_once('+') {
        Some((text, build)) => (text, Some(build)),
        None => (text, None),
    };
    let (numbers, before) = match text.split_once('-') {
        Some((numbers, before)) => (numbers, Some(before)),
        None => (text, None),
    };
    let mut order = Vec::with_capacity(2 * text.len() + 8);
    for (at, part) in numbers.split('.').enumerate() {
        if !is_number(part) {
            return None;
        }
        if at > 0 {
            order.push(b'.');
        }
        push_number(part, &mut order);
    }
    order.push(if before.is_some() { BEFORE_RELEASE } else { RELEASE });
    for (at, part) in before.iter().flat_map(|before| before.split('.')).enumerate() {
        if at > 0 {
            order.push(b'.');
        }
        let is_digits = part.bytes().all(|byte| byte.is_ascii_digit());
        match part {
            part if is_number(part) => push_number(part, &mut order),
            part if is_word(part) && !is_digits => order.extend(part.as_bytes()),
            _ => return None,
        }
    }
    if let Some(build) = build {
        if !build.split('.').all(is_word) {
            return None;
        }
        order.push(b'+');
        order.extend(build.as_bytes());
    }
    Some(order)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_in_order() {
        let sorted = [
            "0",
            "1.0-1",
            "1.0-1.1",
            "1.0-1.a",
            "1.0-2",
            "1.0-11",
            "1.0--",
            "1.0-1a",
            "1.0-A",
            "1.0-a1",
            "1.0-alpha",
            "1.0-alpha+c",
            "1.0-alpha-b",
            "1.0-alpha.1",
            "1.0-alpha.beta",
            "1.0",
            "1.0+a",
            "1.0+b",
            "1.0+b.1",
            "1.0.0",
            "1.0.1-x",
            "2",
            "10",
            "999999999.1",
            "",
            "01.2",
            "1.0 ",
            "1.0+b_",
            "1.0-",
            "1.0-01",
            "a",
            "v1.0",
            "ä",
        ];
        for pair in sorted.windows(2) {
            let [one, two] = [pair[0], pair[1]].map(|text| SoftwareVersion::new(text.into()));
            assert!(one < two, "{one:?} {two:?}");
        }
    }
}
