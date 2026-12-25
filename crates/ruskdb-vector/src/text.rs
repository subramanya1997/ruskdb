//! Vectors written as text, and numbers the way Java writes them.

use base64::Engine;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

/// Takes text with and without the padding at its end.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

use crate::{Element, Numbers, bfloats};

/// Reads a vector written as text: as hexadecimal digits, two to a byte,
/// where the vector is of bytes, or else as base64. Numbers of more than a
/// byte have their most significant one first. Of such vectors `dims` tells
/// apart those of 32 and of 16 bits; if it is not known they are taken to
/// have 32.
pub fn decode(text: &str, element: Element, dims: Option<usize>) -> Result<Numbers, String> {
    let wanted = dims.map(|dims| element.bytes(dims));
    if !element.is_float()
        && let Some(bytes) = hexadecimal(text)
        && wanted.is_none_or(|wanted| bytes.len() == wanted)
    {
        return Ok(Numbers::Bytes(bytes));
    }
    let bytes = BASE64
        .decode(text)
        .map_err(|_| "failed to decode vector: value must be a valid base64 string".to_string())?;
    if !element.is_float() {
        if let Some(wanted) = wanted.filter(|wanted| bytes.len() != *wanted) {
            return Err(format!(
                "failed to decode vector: Base64 decoded vector byte length [{}] does not match the expected \
                 length of [{wanted}] for dimension count [{}]",
                bytes.len(),
                dims.unwrap_or_default()
            ));
        }
        return Ok(Numbers::Bytes(bytes.into_iter().map(|b| b as i8).collect()));
    }
    let wide = bytes.len() % 4 == 0 && dims.is_none_or(|dims| bytes.len() == dims * 4);
    if wide {
        let floats = bytes.chunks_exact(4).map(|b| f32::from_be_bytes([b[0], b[1], b[2], b[3]]));
        return Ok(Numbers::Floats(floats.collect()));
    }
    if dims.is_some_and(|dims| bytes.len() == dims * 2) {
        let turned: Vec<u8> = bytes.chunks_exact(2).flat_map(|b| [b[1], b[0]]).collect();
        return Ok(Numbers::Floats(bfloats(&turned).collect()));
    }
    Err(match dims {
        Some(dims) => format!(
            "failed to decode vector: Base64 decoded vector byte length [{}] does not match the expected length \
             of [{}] or [{}] for dimension count [{dims}]",
            bytes.len(),
            dims * 4,
            dims * 2
        ),
        None => format!(
            "failed to decode vector: Base64 decoded vector byte length [{}] is not a multiple of [4]",
            bytes.len()
        ),
    })
}

fn hexadecimal(text: &str) -> Option<Vec<i8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok().map(|b| b as i8))
        .collect()
}

/// The base64 text of a vector, as [`decode`] reads it.
pub fn encode(numbers: &Numbers) -> String {
    let bytes: Vec<u8> = match numbers {
        Numbers::Floats(floats) => floats.iter().flat_map(|n| n.to_be_bytes()).collect(),
        Numbers::Bytes(bytes) => bytes.iter().map(|b| *b as u8).collect(),
    };
    BASE64.encode(bytes)
}

/// A number as Java writes it.
pub(crate) fn float(number: f32) -> String {
    let size = number.abs();
    if number.is_nan() {
        "NaN".into()
    } else if number.is_infinite() {
        if number > 0.0 { "Infinity".into() } else { "-Infinity".into() }
    } else if size == 0.0 || (1e-3..1e7).contains(&size) {
        format!("{number:?}")
    } else {
        let text = format!("{number:E}");
        match text.split_once('E') {
            Some((digits, power)) if !digits.contains('.') => format!("{digits}.0E{power}"),
            _ => text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_told_apart_by_its_length() {
        let bytes = |text, dims| decode(text, Element::Byte, dims);
        assert_eq!(bytes("0102ff", Some(3)), Ok(Numbers::Bytes(vec![1, 2, -1])));
        assert_eq!(bytes("AQID", Some(3)), Ok(Numbers::Bytes(vec![1, 2, 3])));
        // Four hexadecimal digits are three bytes of base64.
        assert_eq!(bytes("0102", Some(3)), Ok(Numbers::Bytes(vec![-45, 93, 54])));
        assert!(bytes("0102030", Some(3)).unwrap_err().contains("byte length [5] does not match"));
        assert!(bytes("?", Some(3)).unwrap_err().contains("valid base64"));

        let floats = |text, dims| decode(text, Element::Float, dims);
        let one_two_three = Numbers::Floats(vec![1.0, 2.0, 3.0]);
        assert_eq!(floats("P4AAAEAAAABAQAAA", Some(3)).as_ref(), Ok(&one_two_three));
        assert_eq!(floats("P4AAAEAAAABAQAAA", None).as_ref(), Ok(&one_two_three));
        assert_eq!(floats("P4BAAEBA", Some(3)).as_ref(), Ok(&one_two_three));
        assert_eq!(encode(&one_two_three), "P4AAAEAAAABAQAAA");
        assert!(floats("P4AAAEAAAAA=", Some(3)).unwrap_err().contains("[8] does not match the expected"));
        assert!(floats("abc", Some(3)).unwrap_err().contains("byte length [2]"));
    }

    #[test]
    fn numbers_are_written_like_java_does() {
        for (number, text) in [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (1e30, "1.0E30"),
            (1.25e-4, "1.25E-4"),
            (12_345_678.0, "1.2345678E7"),
            (-0.0, "-0.0"),
        ] {
            assert_eq!(float(number), text);
        }
    }
}
