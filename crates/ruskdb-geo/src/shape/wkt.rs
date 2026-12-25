//! Shapes as well-known text.

use std::fmt::Write;

use super::geometry::{Geometry, Kind, Position, Rings};
use super::reading::{DEPTH, Reading};
use crate::read::parse_number;

/// Words, numbers and signs, one after another.
struct Tokens<'a> {
    rest: &'a str,
}

/// What is said where the text ends too early.
const END: &str = "END-OF-STREAM";

impl<'a> Tokens<'a> {
    fn next(&mut self) -> Option<&'a str> {
        loop {
            self.rest = self.rest.trim_start();
            match self.rest.strip_prefix('#') {
                Some(comment) => self.rest = comment.split_once('\n').map_or("", |(_, rest)| rest),
                None => break,
            }
        }
        let first = self.rest.chars().next()?;
        let in_word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-' | '_');
        let end = match in_word(first) {
            true => self.rest.find(|c| !in_word(c)).unwrap_or(self.rest.len()),
            false => first.len_utf8(),
        };
        let (token, rest) = self.rest.split_at(end);
        self.rest = rest;
        Some(token)
    }

    fn peek(&self) -> Option<&'a str> {
        Tokens { rest: self.rest }.next()
    }

    fn shown(&mut self) -> String {
        let token = self.next().map(|token| token.chars().take(50).collect());
        token.unwrap_or_else(|| END.into())
    }

    fn expect(&mut self, sign: &str) -> Result<(), String> {
        if self.peek() == Some(sign) {
            self.next();
            return Ok(());
        }
        Err(format!("expected {sign} but found: '{}'", self.shown()))
    }

    /// Whether another one comes in a list, which else is over.
    fn goes_on(&mut self) -> Result<bool, String> {
        match self.peek() {
            Some(sign @ ("," | ")")) => {
                self.next();
                Ok(sign == ",")
            }
            _ => Err(format!("expected , or ) but found: '{}'", self.shown())),
        }
    }

    fn number(&mut self) -> Result<f64, String> {
        match self.peek() {
            Some("(" | ")" | ",") | None => Err(format!("expected number but found: '{}'", self.shown())),
            Some(word) => {
                self.next();
                let wrong = || format!("invalid number found: {}", word.chars().take(50).collect::<String>());
                parse_number(word).ok_or_else(wrong)
            }
        }
    }

    /// Whether nothing follows after the name of a shape.
    fn is_empty(&mut self) -> Result<bool, String> {
        let is = |token: Option<&str>, words: &[&str]| {
            token.is_some_and(|token| words.iter().any(|word| token.eq_ignore_ascii_case(word)))
        };
        if is(self.peek(), &["z", "m", "zm"]) {
            self.next();
        }
        if is(self.peek(), &["empty"]) {
            self.next();
            return Ok(true);
        }
        self.expect("(").map(|()| false)
    }

    fn position(&mut self) -> Result<Position, String> {
        let (x, y) = (self.number()?, self.number()?);
        let is_over = matches!(self.peek(), Some("," | ")") | None);
        Ok(Position { x, y, z: if is_over { f64::NAN } else { self.number()? } })
    }

    /// What `read` reads several times, with commas between.
    fn list<T>(&mut self, read: impl Fn(&mut Self) -> Result<T, String>) -> Result<Vec<T>, String> {
        let mut all = vec![read(self)?];
        while self.goes_on()? {
            all.push(read(self)?);
        }
        Ok(all)
    }

    fn line(&mut self) -> Result<Vec<Position>, String> {
        self.expect("(")?;
        self.list(Self::position)
    }

    fn rings(&mut self) -> Result<Rings, String> {
        self.expect("(")?;
        self.list(Self::line)
    }

    fn shape(&mut self, rules: Reading, depth: usize) -> Result<Geometry, String> {
        let name = self.next().ok_or_else(|| format!("expected word but found: {END}"))?;
        let kind = Kind::ALL.iter().find(|(kind, known)| {
            let known = if *kind == Kind::Box { "BBOX" } else { known };
            name.eq_ignore_ascii_case(known)
        });
        let Some((kind, _)) = kind else {
            let name: String = name.to_ascii_lowercase().chars().take(50).collect();
            return Err(format!("Unknown geometry type: {name}"));
        };
        if self.peek().is_none() {
            return Err(format!("expected word but found: {END}"));
        }
        if self.is_empty()? {
            return match kind {
                Kind::Polygon => Err("at least 4 polygon points required".into()),
                Kind::Line => Err("at least 2 line points required".into()),
                Kind::Box | Kind::Circle => Err("expected ( but found: 'EMPTY'".into()),
                kind => Ok(Geometry::Nothing(*kind)),
            };
        }
        let one_point = |line: Vec<Position>| match line[..] {
            [alone] => Ok(alone),
            _ => Err("expected ) but found: ','".to_string()),
        };
        Ok(match kind {
            Kind::Point => Geometry::Point(one_point(self.list(Self::position)?)?),
            Kind::MultiPoint => Geometry::MultiPoint(self.list(Self::position)?),
            Kind::Line => Geometry::Line(rules.line(self.list(Self::position)?)?),
            Kind::MultiLine => {
                let lines = self.list(Self::line)?;
                Geometry::MultiLine(lines.into_iter().map(|line| rules.line(line)).collect::<Result<_, _>>()?)
            }
            Kind::Polygon => Geometry::Polygon(rules.rings(self.list(Self::line)?)?),
            Kind::MultiPolygon => {
                let all = self.list(Self::rings)?;
                let all = all.into_iter().map(|rings| rules.rings(rings));
                Geometry::MultiPolygon(all.collect::<Result<_, _>>()?)
            }
            Kind::Collection if depth == 0 => return Err("shapes are too deep in each other".into()),
            Kind::Collection => Geometry::Collection(self.list(|tokens| tokens.shape(rules, depth - 1))?),
            Kind::Box => {
                let mut sides = [0.0; 4];
                for (n, side) in sides.iter_mut().enumerate() {
                    if n > 0 {
                        self.expect(",")?;
                    }
                    *side = self.number()?;
                }
                self.expect(")")?;
                let [west, east, north, south] = sides;
                rules.rectangle(west, east, north, south)?
            }
            Kind::Circle => {
                let (x, y, radius) = (self.number()?, self.number()?, self.number()?);
                self.expect(")")?;
                rules.circle(Position { x, y, z: f64::NAN }, radius)?
            }
        })
    }
}

impl Reading {
    /// A shape at the beginning of a text. What comes after it is of no
    /// interest.
    pub(super) fn text(self, text: &str) -> Result<Geometry, String> {
        Tokens { rest: text }.shape(self, DEPTH)
    }
}

/// Writes all of them with commas between, in parentheses.
fn list<T>(out: &mut String, comma: &str, all: &[T], write: impl Fn(&mut String, &T)) {
    out.push('(');
    for (n, one) in all.iter().enumerate() {
        if n > 0 {
            out.push_str(comma);
        }
        write(out, one);
    }
    out.push(')');
}

/// As Java writes it.
fn number(out: &mut String, number: f64) {
    let size = number.abs();
    let _ = if size == 0.0 || (1e-3..1e7).contains(&size) || !size.is_finite() {
        write!(out, "{number:?}")
    } else {
        let text = format!("{number:e}");
        let (digits, power) = text.split_once('e').unwrap_or((&text, "0"));
        write!(out, "{digits}{}E{power}", if digits.contains('.') { "" } else { ".0" })
    };
}

fn position(out: &mut String, at: &Position) {
    number(out, at.x);
    out.push(' ');
    number(out, at.y);
    if !at.z.is_nan() {
        out.push(' ');
        number(out, at.z);
    }
}

fn line(out: &mut String, places: &Vec<Position>) {
    list(out, ", ", places, position);
}

fn rings(out: &mut String, rings: &Rings) {
    list(out, ", ", rings, line);
}

impl Geometry {
    /// As well-known text.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        let kind = self.kind();
        let name = if kind == Kind::Box { "BBOX" } else { kind.name() };
        out.push_str(&name.to_ascii_uppercase());
        out.push(' ');
        match self {
            Self::Nothing(_) => out.push_str("EMPTY"),
            Self::Point(at) => list(out, "", &[*at], position),
            Self::MultiPoint(places) | Self::Line(places) => line(out, places),
            Self::MultiLine(lines) => list(out, ",", lines, line),
            Self::Polygon(all) => rings(out, all),
            Self::MultiPolygon(all) => list(out, ",", all, rings),
            Self::Collection(all) => list(out, ",", all, |out, one| one.write(out)),
            Self::Box { west, east, north, south } => {
                list(out, ", ", &[*west, *east, *north, *south], |out, side| number(out, *side));
            }
            Self::Circle { centre, radius } => {
                list(out, " ", &[centre.x, centre.y, *radius], |out, value| number(out, *value));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Geometry, String> {
        Reading::default().text(text)
    }

    #[test]
    fn what_is_written_is_read_again() {
        for text in [
            "POINT (1.5 -2.0)",
            "POINT (1.0 2.0 3.0)",
            "POINT EMPTY",
            "MULTIPOINT (1.0 2.0, 3.0 4.0)",
            "LINESTRING (1.0 2.0, 3.0 1.0E-5)",
            "MULTILINESTRING ((1.0 2.0, 3.0 4.0),(5.0 6.0, 7.0 8.0))",
            "POLYGON ((0.0 0.0, 9.0 0.0, 9.0 9.0, 0.0 0.0), (5.0 1.0, 8.0 1.0, 8.0 5.0, 5.0 1.0))",
            "MULTIPOLYGON (((0.0 0.0, 9.0 0.0, 9.0 1.2345678E8, 0.0 0.0)))",
            "GEOMETRYCOLLECTION (POINT (1.0 2.0),BBOX (1.0, 2.0, 4.0, 3.0))",
            "CIRCLE (1.0 2.0 30.0)",
        ] {
            assert_eq!(read(text).unwrap().to_text(), text);
        }
        let loose = "point\t( +1 # a remark\n .5e1 ) and more";
        assert_eq!(read(loose).unwrap().to_text(), "POINT (1.0 5.0)");
    }

    #[test]
    fn says_what_is_wrong() {
        for (text, why) in [
            ("", "expected word but found: END-OF-STREAM"),
            ("POINT", "expected word but found: END-OF-STREAM"),
            ("nonsense (1 2)", "Unknown geometry type: nonsense"),
            ("POINT (1)", "expected number but found: ')'"),
            ("POINT (1 2", "expected , or ) but found: 'END-OF-STREAM'"),
            ("POINT (1 0x10)", "invalid number found: 0x10"),
            ("POINT (1 NaN)", "invalid number found: NaN"),
            ("LINESTRING (1 2)", "at least two points in the line is required"),
            ("POLYGON ((0 0, 1 0, 0 0))", "at least 4 polygon points required"),
            ("BBOX (1, 2, 3, 4)", "max y cannot be less than min y"),
            ("CIRCLE (1 2 -3)", "the radius must be a distance"),
        ] {
            assert_eq!(read(text).unwrap_err(), why, "{text}");
        }
        let open = "POLYGON ((0 0, 9 0, 9 9, 0 9))";
        assert!(read(open).unwrap_err().starts_with("first and last points of the linear ring must be"));
        assert!(Reading { closes: true, ..Reading::default() }.text(open).is_ok());
        let deep = "GEOMETRYCOLLECTION (".repeat(10_000);
        assert_eq!(read(&deep).unwrap_err(), "shapes are too deep in each other");
    }
}
