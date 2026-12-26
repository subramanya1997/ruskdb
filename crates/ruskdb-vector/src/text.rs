//! Vectors written as text, and numbers the way Java writes them.

use base64::Engine;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

/// Takes text with and without the padding at its end, whatever the bits
/// say that belong to no byte.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

use crate::{Element, Numbers, bfloats};

/// Reads a vector written as text in a document: as base64, or if it is one
/// of bytes as hexadecimal digits, two to a byte. Numbers of more than a byte
/// have their most significant one first. Of such vectors `dims` tells apart
/// those of 32 and of 16 bits; if it is not known they are taken to have 32,
/// and digits that make whole groups of base64 are taken to be that.
pub fn decode(text: &str, element: Element, dims: Option<usize>) -> Result<Numbers, String> {
    read(text, element, dims, !element.is_float())
}

/// The same for a vector to look for. Hexadecimal digits may stand for
/// numbers of any kind here, each a byte.
pub fn decode_query(text: &str, element: Element, dims: usize) -> Result<Numbers, String> {
    read(text, element, Some(dims), true)
}

fn read(text: &str, element: Element, dims: Option<usize>, takes_digits: bool) -> Result<Numbers, String> {
    let digits = if takes_digits { hexadecimal(text) } else { None };
    let bytes = BASE64.decode(text).ok();
    let each = if element == Element::Bit { 8 } else { 1 };
    let of_digits = |bytes: Vec<i8>| match element.is_float() {
        true => Numbers::Floats(bytes.into_iter().map(f32::from).collect()),
        false => Numbers::Bytes(bytes),
    };
    let Some(dims) = dims else {
        return match (bytes, digits) {
            // Only base64 that was not padded has a length like this.
            (_, Some(digits)) if !text.len().is_multiple_of(4) => Ok(of_digits(digits)),
            (Some(bytes), _) if !element.is_float() => Ok(signed(bytes)),
            (Some(bytes), _) if bytes.len() % 4 == 0 => Ok(floats(&bytes)),
            (Some(bytes), _) => Err(format!(
                "failed to decode vector: Base64 decoded vector byte length [{}] is not a multiple of [4]",
                bytes.len()
            )),
            (None, Some(digits)) => Ok(of_digits(digits)),
            (None, None) => Err(neither(takes_digits)),
        };
    };
    match (digits, bytes) {
        (Some(digits), _) if digits.len() * each == dims => Ok(of_digits(digits)),
        (_, Some(bytes)) if !element.is_float() && bytes.len() * each == dims => Ok(signed(bytes)),
        (_, Some(bytes)) if element.is_float() && bytes.len() == dims * 4 => Ok(floats(&bytes)),
        (_, Some(bytes)) if element.is_float() && bytes.len() == dims * 2 => {
            let turned: Vec<u8> = bytes.chunks_exact(2).flat_map(|b| [b[1], b[0]]).collect();
            Ok(Numbers::Floats(bfloats(&turned).collect()))
        }
        (Some(digits), _) => Err(format!(
            "failed to decode vector: hex-decoded vector has a different number of dimensions [{}] than the \
             expected [{dims}]",
            digits.len() * each
        )),
        (None, Some(bytes)) => {
            let expected = match element.is_float() {
                true => format!("[{}] or [{}]", dims * 4, dims * 2),
                false => format!("[{}]", element.bytes(dims)),
            };
            Err(format!(
                "failed to decode vector: Base64 decoded vector byte length [{}] does not match the expected \
                 length of {expected} for dimension count [{dims}]",
                bytes.len()
            ))
        }
        (None, None) => Err(neither(takes_digits)),
    }
}

fn neither(takes_digits: bool) -> String {
    let kinds = if takes_digits { "base64 or hex" } else { "base64" };
    format!("failed to decode vector: value must be a valid {kinds} string")
}

fn signed(bytes: Vec<u8>) -> Numbers {
    Numbers::Bytes(bytes.into_iter().map(|b| b as i8).collect())
}

fn floats(bytes: &[u8]) -> Numbers {
    let floats = bytes.chunks_exact(4).map(|b| f32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    Numbers::Floats(floats.collect())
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

pub(crate) fn to_hexadecimal(bytes: &[i8]) -> String {
    let digit = |half: u8| char::from_digit(half.into(), 16).unwrap_or_default();
    bytes.iter().flat_map(|byte| [digit(*byte as u8 >> 4), digit(*byte as u8 & 15)]).collect()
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
        assert_eq!(bytes("0102", None), Ok(Numbers::Bytes(vec![-45, 93, 54])));
        assert_eq!(bytes("0102ff", None), Ok(Numbers::Bytes(vec![1, 2, -1])));
        assert_eq!(bytes("ff", Some(1)), Ok(Numbers::Bytes(vec![-1])));
        assert!(bytes("0102030a", Some(3)).unwrap_err().contains("dimensions [4] than the expected [3]"));
        assert!(bytes("01020z", Some(3)).unwrap_err().contains("byte length [4] does not match"));
        assert!(bytes("?", Some(3)).unwrap_err().contains("valid base64 or hex string"));
        assert!(decode("0102", Element::Bit, Some(8)).unwrap_err().contains("dimensions [16] than"));

        let floats = |text, dims| decode(text, Element::Float, dims);
        let one_two_three = Numbers::Floats(vec![1.0, 2.0, 3.0]);
        assert_eq!(floats("P4AAAEAAAABAQAAA", Some(3)).as_ref(), Ok(&one_two_three));
        assert_eq!(floats("P4AAAEAAAABAQAAA", None).as_ref(), Ok(&one_two_three));
        assert_eq!(floats("P4BAAEBA", Some(3)).as_ref(), Ok(&one_two_three));
        assert_eq!(encode(&one_two_three), "P4AAAEAAAABAQAAA");
        assert!(floats("P4AAAEAAAAA=", Some(3)).unwrap_err().contains("[8] does not match the expected"));
        assert!(floats("abc", Some(3)).unwrap_err().contains("byte length [2]"));
    }

    /// Digits are taken for numbers of any kind in a search, and not in a
    /// document.
    #[test]
    fn digits_stand_for_floats_only_in_searches() {
        let query = |text| decode_query(text, Element::Float, 3);
        assert_eq!(query("0102ff"), Ok(Numbers::Floats(vec![1.0, 2.0, -1.0])));
        assert_eq!(query("P4AAAEAAAABAQAAA"), Ok(Numbers::Floats(vec![1.0, 2.0, 3.0])));
        assert!(query("0102").unwrap_err().contains("dimensions [2] than the expected [3]"));
        assert!(query("?").unwrap_err().contains("valid base64 or hex string"));
        let document = decode("0102ff", Element::Float, Some(3)).unwrap_err();
        assert!(document.contains("byte length [4] does not match the expected length of [12] or [6]"));
        assert!(decode("?", Element::Float, Some(3)).unwrap_err().contains("valid base64 string"));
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
