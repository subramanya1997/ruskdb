//! URLs and e-mail addresses, which `uax_url_email` keeps in one piece.
//! The rules are those of Lucene's tokenizer of that name.

use std::collections::HashSet;
use std::net::Ipv6Addr;
use std::sync::LazyLock;

use icu_properties::props::GeneralCategory;

use crate::{Kind, unicode};

/// Something other than a word that starts at a place in a text.
pub(crate) struct Found {
    pub(crate) end: usize,
    /// How far the text was read to be sure, which decides between this and
    /// a word that starts at the same place.
    pub(crate) reach: usize,
    pub(crate) kind: Kind,
}

/// The names a host may end in when nothing else says that it is one.
static TOP_LEVEL: LazyLock<HashSet<&str>> =
    LazyLock::new(|| include_str!("../data/top-level-domains.txt").lines().collect());

const LONGEST_TOP_LEVEL: usize = 24;

/// The address at `at` that reaches farthest.
pub(crate) fn longest(text: &str, at: usize) -> Option<Found> {
    let bytes = text.as_bytes();
    if !bytes.get(at).is_some_and(|b| is_atom(*b) || matches!(b, b'"' | b'[')) {
        return None;
    }
    let url = scheme_url(bytes, at)
        .or_else(|| plain_url(bytes, at))
        .or_else(|| bare_host(text, at))
        .map(|end| Found { end, reach: end, kind: Kind::Url });
    let email = email(bytes, at).map(|end| Found { end, reach: end, kind: Kind::Email });
    let link = after_word(bytes, at, "mailto:").and_then(|from| self::email(bytes, from));
    let link = link.map(|reach| Found { end: at + "mailto".len(), reach, kind: Kind::AlphaNum });
    // Of those that reach as far, the first counts.
    [link, email].into_iter().flatten().fold(url, |best, other| match best {
        Some(best) if best.reach >= other.reach => Some(best),
        _ => Some(other),
    })
}

fn after_word(bytes: &[u8], at: usize, word: &str) -> Option<usize> {
    let end = at + word.len();
    bytes.get(at..end).filter(|start| start.eq_ignore_ascii_case(word.as_bytes())).map(|_| end)
}

/// The end of a run of bytes, among which `%41` counts as one character.
fn run(bytes: &[u8], mut at: usize, accepts: impl Fn(u8) -> bool) -> usize {
    loop {
        at += match bytes.get(at) {
            Some(b'%') if bytes.get(at + 1..at + 3).is_some_and(|d| d.iter().all(u8::is_ascii_hexdigit)) => 3,
            Some(b) if accepts(*b) => 1,
            _ => return at,
        }
    }
}

fn is_plain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn is_delimiter(b: u8) -> bool {
    matches!(b, b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=')
}

fn scheme_url(bytes: &[u8], at: usize) -> Option<usize> {
    if let Some(from) = after_word(bytes, at, "http://").or_else(|| after_word(bytes, at, "https://")) {
        return Some(rest_of_url(bytes, authority(bytes, from)?));
    }
    let path = |from: usize| {
        let accepts = |b| is_plain(b) || matches!(b, b'/' | b'?' | b':' | b'@' | b'&' | b'=');
        (bytes.get(from) == Some(&b'/')).then(|| run(bytes, from, accepts))
    };
    if let Some(from) = after_word(bytes, at, "ftp://") {
        let mut end = path(authority(bytes, from)?)?;
        if let Some(kind) = after_word(bytes, end, ";type=")
            && bytes.get(kind).is_some_and(|b| matches!(b.to_ascii_lowercase(), b'a' | b'i' | b'd'))
        {
            end = kind + 1;
        }
        return Some(fragment(bytes, end));
    }
    let from = after_word(bytes, at, "file://")?;
    path(host(bytes, from).unwrap_or(from)).map(|end| fragment(bytes, end))
}

/// A URL without `http://` is one if the host ends in a known name and
/// something follows it.
fn plain_url(bytes: &[u8], at: usize) -> Option<usize> {
    let end = known_host(bytes, at)?;
    let end =
        port(bytes, end).or_else(|| matches!(bytes.get(end), Some(b'/' | b'?' | b'#')).then_some(end))?;
    Some(rest_of_url(bytes, end))
}

/// A host by itself, unless what follows makes it part of a longer word.
fn bare_host(text: &str, at: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let end = known_host(bytes, at)?;
    let Some(next) = text[end..].chars().next() else {
        return match bytes[end - 1] {
            b'.' => Some(end - 1),
            // Lucene would have to see more to know that a number is over.
            b if b.is_ascii_digit() && bytes[end - 2] != b'.' && address(bytes, at).is_some() => None,
            _ => Some(end),
        };
    };
    let mark = |c| {
        use GeneralCategory::*;
        matches!(
            unicode::category(c),
            NonspacingMark
                | SpacingMark
                | EnclosingMark
                | ConnectorPunctuation
                | DecimalNumber
                | LetterNumber
        )
    };
    (next != '-' && !next.is_alphabetic() && !mark(next)).then_some(end)
}

/// Path, query and fragment, as far as there are any.
fn rest_of_url(bytes: &[u8], at: usize) -> usize {
    let mut end = at;
    if bytes.get(end) == Some(&b'/') {
        end = run(bytes, end, |b| is_plain(b) || matches!(b, b'/' | b';' | b':' | b'@' | b'&' | b'='));
    }
    if bytes.get(end) == Some(&b'?') {
        end = run(bytes, end + 1, in_query);
    }
    fragment(bytes, end)
}

fn in_query(b: u8) -> bool {
    is_plain(b) || is_delimiter(b) || matches!(b, b':' | b'@' | b'/' | b'?')
}

fn fragment(bytes: &[u8], at: usize) -> usize {
    match bytes.get(at) {
        Some(b'#') => run(bytes, at + 1, in_query),
        _ => at,
    }
}

/// `user:password@host:port`, of which only the host is needed.
fn authority(bytes: &[u8], at: usize) -> Option<usize> {
    let part = |at| run(bytes, at, |b| is_plain(b) || is_delimiter(b));
    let mut login = part(at);
    if bytes.get(login) == Some(&b':') {
        login = part(login + 1);
    }
    let named = (bytes.get(login) == Some(&b'@')).then(|| host(bytes, login + 1)).flatten();
    let end = named.or_else(|| host(bytes, at))?;
    Some(port(bytes, end).unwrap_or(end))
}

fn port(bytes: &[u8], at: usize) -> Option<usize> {
    let digits = bytes.get(at + 1..)?.iter().take(5).take_while(|b| b.is_ascii_digit()).count();
    (bytes[at] == b':' && digits > 0).then_some(at + 1 + digits)
}

/// A host after a scheme, which may be any name.
fn host(bytes: &[u8], at: usize) -> Option<usize> {
    if let Some(end) = bracketed_address(bytes, at) {
        return Some(end);
    }
    let mut end = label(bytes, at)?;
    while bytes.get(end) == Some(&b'.')
        && let Some(next) = label(bytes, end + 1)
    {
        end = next;
    }
    Some(end)
}

/// A part of a host name: letters and digits with hyphens between them.
fn label(bytes: &[u8], at: usize) -> Option<usize> {
    let run = bytes.get(at..)?.iter().take_while(|b| b.is_ascii_alphanumeric() || **b == b'-').count();
    let last = bytes[at..at + run].iter().rposition(|b| *b != b'-')?;
    (bytes[at] != b'-').then_some(at + last + 1)
}

/// A host that is known to be one: an address, or a name that ends in a
/// top-level domain. The latter may have a dot after it.
fn known_host(bytes: &[u8], at: usize) -> Option<usize> {
    bracketed_address(bytes, at).or_else(|| address(bytes, at)).or_else(|| domain(bytes, at))
}

fn domain(bytes: &[u8], at: usize) -> Option<usize> {
    let mut found = None;
    let mut end = label(bytes, at)?;
    while bytes.get(end) == Some(&b'.') {
        let from = end + 1;
        let run = bytes[from..].iter().take_while(|b| b.is_ascii_alphanumeric() || **b == b'-').count();
        let known = (2..=run.min(LONGEST_TOP_LEVEL)).rev().find(|length| {
            let name = String::from_utf8_lossy(&bytes[from..from + length]).to_ascii_lowercase();
            TOP_LEVEL.contains(name.as_str())
        });
        if let Some(length) = known {
            let end = from + length;
            found = Some(end + usize::from(bytes.get(end) == Some(&b'.')));
        }
        match label(bytes, from) {
            Some(next) => end = next,
            None => break,
        }
    }
    found
}

/// An IPv4 address.
fn address(bytes: &[u8], at: usize) -> Option<usize> {
    let mut end = at;
    for part in 0..4 {
        if part > 0 {
            end = (bytes.get(end) == Some(&b'.')).then_some(end + 1)?;
        }
        let digits = bytes.get(end..)?.iter().take_while(|b| b.is_ascii_digit()).count();
        let value =
            bytes[end..end + digits].iter().fold(0, |n: u32, d| n.saturating_mul(10) + u32::from(d - b'0'));
        if !(1..=3).contains(&digits) || value > 255 {
            return None;
        }
        end += digits;
    }
    Some(end)
}

/// An IPv6 address in brackets.
fn bracketed_address(bytes: &[u8], at: usize) -> Option<usize> {
    let inner = bytes.get(at..)?.strip_prefix(b"[")?;
    let length = inner.iter().take(46).position(|b| *b == b']')?;
    std::str::from_utf8(&inner[..length]).ok()?.parse::<Ipv6Addr>().ok()?;
    Some(at + length + 2)
}

fn is_atom(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+,-./=?^_`{|}~".contains(&b)
}

fn email(bytes: &[u8], at: usize) -> Option<usize> {
    let mut end = at;
    loop {
        if bytes.get(end) == Some(&b'"') {
            end = enclosed(bytes, end + 1, b'"')?;
            // Another part may follow after a dot.
            if bytes.get(end) != Some(&b'.') {
                break;
            }
            end += 1;
            continue;
        }
        let run = bytes[end..].iter().take_while(|b| is_atom(**b)).count();
        if run == 0 {
            return None;
        }
        end += run;
        if bytes.get(end) != Some(&b'"') {
            break;
        }
        if run < 2 || bytes[end - 1] != b'.' {
            return None;
        }
    }
    if bytes.get(end) != Some(&b'@') {
        return None;
    }
    match bytes.get(end + 1) {
        Some(b'[') => enclosed(bytes, end + 2, b']'),
        _ => domain(bytes, end + 1),
    }
}

/// The end of text in quotes or brackets, where a backslash makes the next
/// character an ordinary one.
fn enclosed(bytes: &[u8], mut at: usize, close: u8) -> Option<usize> {
    loop {
        match *bytes.get(at)? {
            b if b == close => return Some(at + 1),
            b'\\' if bytes.get(at + 1).is_some_and(u8::is_ascii) => at += 2,
            b'[' if close == b']' => return None,
            0 | b'\t' | b'\n' | b'\r' | b'\\' | 0x7f.. => return None,
            _ => at += 1,
        }
    }
}
