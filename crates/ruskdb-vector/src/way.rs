//! The ways in which vectors are written in documents.
//!
//! The same numbers can be written in many ways. If it is known in which one
//! somebody did it, their text can be made of the numbers again, to the last
//! byte. The ways here are those of the usual libraries, which all write as
//! few digits as tell a number from its neighbours. Text that is written in
//! any other way has none.
//!
//! What a [`code`](Way::code) stands for is kept in files, so it must never
//! change, and neither may a single byte of what is written for it.

use crate::Numbers;
use crate::text::{encode, to_hexadecimal};

/// A way to write a vector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    /// A list of numbers.
    List {
        notation: Notation,
        /// Whether numbers of 32 bits have the digits that tell them from
        /// others of 64 bits: `0.10000000149011612` for `0.1`.
        widened: bool,
        /// Whether there is a space after each comma.
        spaced: bool,
    },
    /// Text in base64.
    Base64,
    /// Text of small hexadecimal digits.
    Hexadecimal,
}

/// How the digits of a number are laid out. All do the same for a number with
/// a fraction that is neither very large nor very small.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notation {
    /// `1.0`, `0.00012`, `1.2e-7`, as Rust programs do.
    Rust,
    /// `1.0`, `0.00012`, `1.2e-05`, `1e-07`.
    Python,
    /// `1`, `0.00012`, `1.2e-7`: JavaScript and Go.
    JavaScript,
    /// `1.0`, `1.2E-4`, `1.0E-7`.
    Java,
}

impl Notation {
    const ALL: [Self; 4] = [Self::Rust, Self::Python, Self::JavaScript, Self::Java];

    /// Whether they all write this number the same.
    fn agree_on(number: f64) -> bool {
        (1e-3..1e7).contains(&number.abs()) && number.fract() != 0.0
    }
}

/// A number, of which `digits` are the significant ones and the first of them
/// counts so many tens.
struct Decimal<'a> {
    is_negative: bool,
    digits: &'a str,
    exponent: i32,
}

impl<'a> Decimal<'a> {
    /// Takes apart what [`zmij`] makes of a number. The digits go to `room`.
    fn of(text: &str, room: &'a mut String) -> Self {
        let (is_negative, text) = text.strip_prefix('-').map_or((false, text), |text| (true, text));
        let (mantissa, exponent) = text.split_once('e').unwrap_or((text, "0"));
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        room.clear();
        room.extend([whole, fraction]);
        let zeros = room.len() - room.trim_start_matches('0').len();
        let exponent = exponent.parse::<i32>().unwrap_or(0) + whole.len() as i32 - 1 - zeros as i32;
        let digits = room.trim_matches('0');
        match digits.is_empty() {
            true => Self { is_negative, digits: "0", exponent: 0 },
            false => Self { is_negative, digits, exponent },
        }
    }

    fn write(&self, notation: Notation, out: &mut String) {
        let Self { is_negative, digits, exponent } = *self;
        let (plain, point_zero) = match notation {
            Notation::Rust => (-5..16, true),
            Notation::Python => (-4..16, true),
            Notation::JavaScript => (-6..21, false),
            Notation::Java => (-3..7, true),
        };
        if is_negative {
            out.push('-');
        }
        if plain.contains(&exponent) {
            if exponent < 0 {
                out.push_str("0.");
                out.extend((1..-exponent).map(|_| '0'));
                out.push_str(digits);
                return;
            }
            let whole = exponent as usize + 1;
            match digits.split_at_checked(whole) {
                Some((whole, fraction)) if !fraction.is_empty() => {
                    out.extend([whole, ".", fraction]);
                    return;
                }
                _ => out.push_str(digits),
            }
            out.extend((digits.len()..whole).map(|_| '0'));
            if point_zero {
                out.push_str(".0");
            }
            return;
        }
        let (first, rest) = digits.split_at(1);
        out.push_str(first);
        if !rest.is_empty() {
            out.extend([".", rest]);
        } else if notation == Notation::Java {
            out.push_str(".0");
        }
        let (sign, size) = (if exponent < 0 { "-" } else { "+" }, exponent.unsigned_abs());
        let written = match notation {
            Notation::Rust => format!("e{exponent}"),
            Notation::Python => format!("e{sign}{size:02}"),
            Notation::JavaScript => format!("e{sign}{size}"),
            Notation::Java => format!("E{exponent}"),
        };
        out.push_str(&written);
    }
}

/// Writes numbers one by one.
#[derive(Default)]
struct Pen {
    buffer: zmij::Buffer,
    digits: String,
    made: String,
}

impl Pen {
    /// The number in every notation, if they agree on it.
    #[inline]
    fn plain(&mut self, number: f32, widened: bool) -> Option<&str> {
        let wide = f64::from(number);
        Notation::agree_on(wide).then(|| match widened {
            true => self.buffer.format_finite(wide),
            false => self.buffer.format_finite(number),
        })
    }

    fn in_notation(&mut self, number: f32, widened: bool, notation: Notation) -> &str {
        let text = match widened {
            true => self.buffer.format_finite(f64::from(number)),
            false => self.buffer.format_finite(number),
        };
        let decimal = Decimal::of(text, &mut self.digits);
        self.made.clear();
        decimal.write(notation, &mut self.made);
        &self.made
    }
}

impl Way {
    /// How the vector is written that `text` begins with, and how long that
    /// is. `None` if it does not have these numbers, or has them in no way
    /// that is known.
    pub fn of(text: &str, numbers: &Numbers) -> Option<(Self, usize)> {
        if let Some(inside) = text.strip_prefix('"') {
            let is = |made: String| inside.strip_prefix(&*made)?.starts_with('"').then_some(made.len() + 2);
            let digits = || match numbers {
                Numbers::Bytes(bytes) => is(to_hexadecimal(bytes)).map(|len| (Self::Hexadecimal, len)),
                Numbers::Floats(_) => None,
            };
            return digits().or_else(|| is(encode(numbers)).map(|len| (Self::Base64, len)));
        }
        let comma = text.bytes().position(|byte| byte == b',');
        let spaced = comma.is_some_and(|comma| text.as_bytes().get(comma + 1) == Some(&b' '));
        match numbers {
            Numbers::Bytes(_) => {
                let way = Self::List { notation: Notation::Rust, widened: false, spaced };
                let mut made = String::new();
                way.write(numbers, &mut made);
                text.starts_with(&made).then_some((way, made.len()))
            }
            Numbers::Floats(floats) => {
                let with = |widened| {
                    let (notation, len) = notation_of(text, floats, widened, spaced)?;
                    Some((Self::List { notation, widened, spaced }, len))
                };
                with(false).or_else(|| with(true))
            }
        }
    }

    /// Writes a vector in this way, as it is in JSON.
    pub fn write(self, numbers: &Numbers, out: &mut String) {
        let Self::List { notation, widened, spaced } = self else {
            let text = match (self, numbers) {
                (Self::Hexadecimal, Numbers::Bytes(bytes)) => to_hexadecimal(bytes),
                _ => encode(numbers),
            };
            out.extend(["\"", &text, "\""]);
            return;
        };
        let between = separator(spaced);
        let begin = |at: usize| if at == 0 { "[" } else { between };
        match numbers {
            Numbers::Bytes(bytes) => {
                out.reserve(bytes.len() * (3 + between.len()) + 2);
                for (at, number) in bytes.iter().enumerate() {
                    out.push_str(begin(at));
                    write_byte(*number, out);
                }
            }
            Numbers::Floats(floats) => {
                out.reserve(floats.len() * (if widened { 20 } else { 12 } + between.len()) + 2);
                let mut pen = Pen::default();
                for (at, number) in floats.iter().enumerate() {
                    out.push_str(begin(at));
                    match pen.plain(*number, widened) {
                        Some(text) => out.push_str(text),
                        None => out.push_str(pen.in_notation(*number, widened, notation)),
                    }
                }
            }
        }
        out.push(']');
    }

    /// A letter that stands for it.
    pub fn code(self) -> char {
        let letter = match self {
            Self::List { notation, widened, spaced } => {
                let notation = match notation {
                    Notation::Rust => 0,
                    Notation::Python => 1,
                    Notation::JavaScript => 2,
                    Notation::Java => 3,
                };
                b'a' + notation + 4 * u8::from(widened) + 8 * u8::from(spaced)
            }
            Self::Base64 => b'B',
            Self::Hexadecimal => b'H',
        };
        letter.into()
    }

    pub fn from_code(code: char) -> Option<Self> {
        match code {
            'a'..='p' => {
                let bits = code as usize - 'a' as usize;
                let (widened, spaced) = (bits & 4 != 0, bits & 8 != 0);
                Some(Self::List { notation: Notation::ALL[bits & 3], widened, spaced })
            }
            'B' => Some(Self::Base64),
            'H' => Some(Self::Hexadecimal),
            _ => None,
        }
    }
}

fn separator(spaced: bool) -> &'static str {
    if spaced { ", " } else { "," }
}

fn write_byte(number: i8, out: &mut String) {
    if number < 0 {
        out.push('-');
    }
    let size = number.unsigned_abs();
    for (least, unit) in [(100, 100), (10, 10), (0, 1)] {
        if size >= least {
            out.push(char::from(b'0' + size / unit % 10));
        }
    }
}

/// The notation in which `text` begins with a list of these numbers, and how
/// long the list is.
fn notation_of(text: &str, floats: &[f32], widened: bool, spaced: bool) -> Option<(Notation, usize)> {
    let mut pen = Pen::default();
    let mut left = Notation::ALL.to_vec();
    let mut rest = text.as_bytes();
    let between = separator(spaced).as_bytes();
    for (at, number) in floats.iter().enumerate() {
        rest = rest.strip_prefix(if at == 0 { &b"["[..] } else { between })?;
        if let Some(made) = pen.plain(*number, widened) {
            rest = rest.strip_prefix(made.as_bytes())?;
            continue;
        }
        let end = rest.iter().position(|byte| matches!(byte, b',' | b']'))?;
        let (given, further) = rest.split_at(end);
        left.retain(|notation| pen.in_notation(*number, widened, *notation).as_bytes() == given);
        if left.is_empty() {
            return None;
        }
        rest = further;
    }
    rest = rest.strip_prefix(b"]")?;
    Some((*left.first()?, text.len() - rest.len()))
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    use super::*;

    /// Every kind of number that notations differ in, and what they make of
    /// it. This is in files: if it fails, it is not the test that is wrong.
    #[test]
    fn numbers_are_written_as_they_always_have_been() {
        let floats = [
            0.0,
            -0.0,
            1.0,
            -7.0,
            0.5,
            0.1,
            0.001,
            0.00015,
            9.5e-5,
            1e-5,
            1.25e-6,
            1e-6,
            1.5e-7,
            1234567.8,
            1e7,
            1.5e13,
            1e16,
            1.5e20,
            1e21,
            3.4028235e38,
            1e-45,
        ];
        let numbers = Numbers::Floats(floats.to_vec());
        for (code, text) in [
            (
                'a',
                "[0.0,-0.0,1.0,-7.0,0.5,0.1,0.001,0.00015,0.000095,0.00001,1.25e-6,1e-6,1.5e-7,1234567.8,10000000.0,\
                 15000000000000.0,1e16,1.5e20,1e21,3.4028235e38,1e-45]",
            ),
            (
                'b',
                "[0.0,-0.0,1.0,-7.0,0.5,0.1,0.001,0.00015,9.5e-05,1e-05,1.25e-06,1e-06,1.5e-07,1234567.8,10000000.0,\
                 15000000000000.0,1e+16,1.5e+20,1e+21,3.4028235e+38,1e-45]",
            ),
            (
                'c',
                "[0,-0,1,-7,0.5,0.1,0.001,0.00015,0.000095,0.00001,0.00000125,0.000001,1.5e-7,1234567.8,10000000,\
                 15000000000000,10000000000000000,150000000000000000000,1e+21,3.4028235e+38,1e-45]",
            ),
            (
                'd',
                "[0.0,-0.0,1.0,-7.0,0.5,0.1,0.001,1.5E-4,9.5E-5,1.0E-5,1.25E-6,1.0E-6,1.5E-7,1234567.8,1.0E7,1.5E13,\
                 1.0E16,1.5E20,1.0E21,3.4028235E38,1.0E-45]",
            ),
            (
                'n',
                "[0.0, -0.0, 1.0, -7.0, 0.5, 0.10000000149011612, 0.0010000000474974513, 0.0001500000071246177, \
                 9.500000305706635e-05, 9.999999747378752e-06, 1.249999968422344e-06, 9.999999974752427e-07, \
                 1.500000053056283e-07, 1234567.75, 10000000.0, 15000000266240.0, 1.0000000272564224e+16, \
                 1.500000030061316e+20, 1.0000000200408773e+21, 3.4028234663852886e+38, 1.401298464324817e-45]",
            ),
        ] {
            let way = Way::from_code(code).unwrap();
            let mut made = String::new();
            way.write(&numbers, &mut made);
            assert_eq!(made, text);
            assert_eq!(Way::of(&format!("{text},1]"), &numbers), Some((way, text.len())));
        }
        let bytes = Numbers::Bytes(vec![-128, -100, -99, -10, -1, 0, 9, 10, 99, 100, 127]);
        for (code, text) in [
            ('a', "[-128,-100,-99,-10,-1,0,9,10,99,100,127]"),
            ('i', "[-128, -100, -99, -10, -1, 0, 9, 10, 99, 100, 127]"),
            ('H', r#""809c9df6ff00090a63647f""#),
            ('B', r#""gJyd9v8ACQpjZH8=""#),
        ] {
            let way = Way::from_code(code).unwrap();
            let mut made = String::new();
            way.write(&bytes, &mut made);
            assert_eq!(made, text);
            assert_eq!(Way::of(&format!("{text}}}"), &bytes), Some((way, text.len())));
        }
    }

    #[test]
    fn what_is_written_in_some_way_is_told_from_the_text() {
        let mut random = StdRng::seed_from_u64(3);
        let codes: Vec<char> = ('a'..='p').chain(['B']).collect();
        for round in 0..2000 {
            let number = |random: &mut StdRng| match random.random_range(0..4) {
                0 => f32::from_bits(random.random()),
                1 => random.random::<f32>() * 1e-3,
                2 => f32::from(random.random::<i8>()),
                _ => random.random_range(-1.0..1.0),
            };
            let floats =
                (0..round % 40 + 1).map(|_| number(&mut random)).map(|n| if n.is_finite() { n } else { 1.0 });
            let numbers = Numbers::Floats(floats.collect());
            for code in &codes {
                let way = Way::from_code(*code).unwrap();
                assert_eq!(way.code(), *code);
                let mut text = String::new();
                way.write(&numbers, &mut text);
                let parsed: Vec<&str> =
                    text.trim_matches(['[', ']']).split(", ").flat_map(|t| t.split(',')).collect();
                if let (Numbers::Floats(floats), Way::List { .. }) = (&numbers, way) {
                    assert!(
                        parsed.iter().zip(floats).all(|(text, n)| text.parse::<f32>().unwrap() == *n),
                        "{text}"
                    );
                }
                // Several may do for the same text.
                let (found, len) = Way::of(&text, &numbers).unwrap();
                let mut again = String::new();
                found.write(&numbers, &mut again);
                assert_eq!((again, len), (text.clone(), text.len()));
            }
        }
    }

    #[test]
    fn other_text_is_in_no_way() {
        let floats = Numbers::Floats(vec![0.1, 1.0, 0.0]);
        for text in [
            "[0.10,1.0,0.0]",
            "[1e-1,1.0,0.0]",
            "[0.1,1,0.0]",
            "[0.1,1.0,-0.0]",
            "[0.1,1.0,0.0 ]",
            "[ 0.1,1.0,0.0]",
            "[0.1, 1.0,0.0]",
            "[0.1,1.0, 0.0]",
            "[0.1 ,1.0,0.0]",
            "[0.1,1.0]",
            "[0.1,1.0,0.0,2.0]",
            "[0.1,1.0,0.0",
            "[0.1,1.0,0",
            "[0.100000001,1.0,0.0]",
            "[0.10000000149011612,1.0,0]x[",
            "[+0.1,1.0,0.0]",
            "[]",
            "[",
            "",
            "null",
            "\"",
            "\"zczMPT+AAAAAAAAA",
            "\"zczMPT-AAAAAAAAA\"",
        ] {
            assert_eq!(Way::of(text, &floats), None, "{text}");
        }
        let bytes = Numbers::Bytes(vec![-1, 16]);
        for text in ["[-1,16.0]", "[-1 ,16]", "[-1,+16]", "[-1,016]", "\"FF10\"", "\"/xa=\"", "\"ff10"] {
            assert_eq!(Way::of(text, &bytes), None, "{text}");
        }
    }
}
