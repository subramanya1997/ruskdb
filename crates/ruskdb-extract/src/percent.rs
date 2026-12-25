//! Undoes `%20`.

use ruskdb_common::Problem;

/// Decodes the value of a form, where `+` is a blank.
pub fn decode_form(text: &str) -> Result<String, Problem> {
    let illegal = |why: String| Problem::bad("illegal_argument_exception", format!("URLDecoder: {why}"));
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        match byte {
            b'+' => out.push(b' '),
            b'%' => {
                let (Some(high), Some(low)) = (rest.next(), rest.next()) else {
                    return Err(illegal("Incomplete trailing escape (%) pattern".to_string()));
                };
                let digit = |byte: u8| {
                    (byte as char).to_digit(16).ok_or_else(|| {
                        illegal(format!(
                            "Illegal hex characters in escape (%) pattern - not a hexadecimal digit: \"{}\" = {byte}",
                            byte as char
                        ))
                    })
                };
                out.push((digit(high)? * 16 + digit(low)?) as u8);
            }
            other => out.push(other),
        }
    }
    Ok(lossy(out))
}

/// Decodes what is known to have only valid escapes. Others stay as they are.
pub(crate) fn decode_valid(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((first, after)) = rest.split_first() {
        let digit = |at: usize| after.get(at).and_then(|byte| (*byte as char).to_digit(16));
        match (first, digit(0), digit(1)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                rest = &after[2..];
            }
            _ => {
                out.push(*first);
                rest = after;
            }
        }
    }
    lossy(out)
}

fn lossy(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}
