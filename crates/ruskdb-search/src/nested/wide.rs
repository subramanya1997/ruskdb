//! Integers of more than 64 bits. JSON values would hold them as fractions,
//! so that they came out of a document other than they went in.

/// What makes such a number known where it is kept as a string: a character
/// that has no meaning of its own.
const MARK: &str = "\u{F0000}";
/// How it may begin where characters are given by their numbers.
const SPELLED: &str = "\\udb80";

/// The same JSON with a string in place of each. `None` if there are none, or
/// if they could be taken for other strings.
pub(super) fn hide(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    // Most documents have no such number.
    let mut digits = 0;
    let is_long = |byte: &u8| {
        digits = if byte.is_ascii_digit() { digits + 1 } else { 0 };
        digits > 18
    };
    if !bytes.iter().any(is_long) {
        return None;
    }
    if raw.contains(MARK) || raw.to_ascii_lowercase().contains(SPELLED) {
        return None;
    }
    let (mut out, mut at, mut copied) = (String::new(), 0, 0);
    while at < bytes.len() {
        let start = at;
        match bytes[at] {
            b'"' => {
                at += 1;
                while at < bytes.len() && bytes[at] != b'"' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                at += 1;
            }
            b'-' | b'0'..=b'9' => {
                let is_part = |byte: &&u8| matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9');
                at += bytes[at..].iter().take_while(is_part).count();
                let number = &raw[start..at];
                let digits = number.strip_prefix('-').unwrap_or(number);
                let is_whole = digits.bytes().all(|byte| byte.is_ascii_digit());
                if is_whole && number.parse::<i64>().is_err() && number.parse::<u64>().is_err() {
                    out.push_str(&raw[copied..start]);
                    out.extend(["\"", MARK, number, "\""]);
                    copied = at;
                }
            }
            _ => at += 1,
        }
    }
    if copied == 0 {
        return None;
    }
    out.push_str(&raw[copied..]);
    Some(out)
}

/// JSON made of what was in the hidden one, with the numbers again.
pub(super) fn put_back(json: &str) -> String {
    let quoted = format!("\"{MARK}");
    let mut parts = json.split(&quoted);
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let (number, rest) = part.split_once('"').unwrap_or((part, ""));
        out.extend([number, rest]);
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::{hide, put_back};

    #[test]
    fn large_integers_come_back_as_they_were() {
        let raw = r#"{"a":[123456789012345678901234567890,-18446744073709551616,18446744073709551615],
            "b\"9":"9\\\"99999999999999999999","c":-9223372036854775808,"d":1234567890123456789012.5,"e":1}"#;
        let hidden = hide(raw).unwrap();
        let read: Value = serde_json::from_str(&hidden).unwrap();
        assert_eq!(read["a"][2], u64::MAX);
        assert_eq!(read["c"], i64::MIN);
        assert_eq!(put_back(&hidden), raw);
        let shown = put_back(&read.to_string());
        assert!(shown.starts_with(r#"{"a":[123456789012345678901234567890,-18446744073709551616,18446744"#));
        assert!(shown.contains(r#""b\"9":"9\\\"99999999999999999999""#), "{shown}");

        for raw in [
            r#"{"a":1,"b":"12345678901234567890"}"#,
            "{}",
            r#"{"a":1234567890123456789}"#,
            // Strings that look like what is made of them.
            "{\"a\":\"\u{F0000}x\",\"b\":99999999999999999999}",
            r#"{"a":"\uDB80\udc00x","b":99999999999999999999}"#,
        ] {
            assert!(hide(raw).is_none(), "{raw}");
        }
    }
}
