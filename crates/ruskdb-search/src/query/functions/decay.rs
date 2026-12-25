//! `gauss`, `exp` and `linear`: a document counts for less the further away
//! the value of a field is from another one.

use std::fmt;

use ruskdb_common::Result;
use serde_json::{Map, Value};
use tantivy::{DocId, SegmentReader};

use super::numbers::{FieldColumn, Numbers};
use crate::aggs::java_double;
use crate::query::options::{Options, failed_to_create, illegal, not_yet, scalar_text, unreadable};
use crate::query::{Building, dates};
use crate::request::time_value;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Curve {
    Gauss,
    Exp,
    Linear,
}

/// Which of several distances counts.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Min,
    Max,
    Avg,
    Sum,
    Median,
}

impl Mode {
    fn parse(name: &str) -> Result<Self> {
        Ok(match name.to_ascii_lowercase().as_str() {
            "min" => Self::Min,
            "max" => Self::Max,
            "avg" => Self::Avg,
            "sum" => Self::Sum,
            "median" => Self::Median,
            _ => return Err(illegal(format!("Illegal sort mode: {name}"))),
        })
    }

    /// None of none.
    fn of(self, all: &mut [f64]) -> Option<f64> {
        let count = all.len();
        if count < 2 {
            return all.first().copied();
        }
        Some(match self {
            Self::Min => all.iter().copied().fold(f64::INFINITY, f64::min),
            Self::Max => all.iter().copied().fold(0.0, f64::max),
            Self::Sum => all.iter().sum(),
            Self::Avg => all.iter().sum::<f64>() / count as f64,
            Self::Median => {
                all.sort_unstable_by(f64::total_cmp);
                let middle = all[count / 2];
                if count % 2 == 1 { middle } else { (all[count / 2 - 1] + middle) / 2.0 }
            }
        })
    }
}

#[derive(Debug, Clone)]
pub(super) struct Decay {
    curve: Curve,
    field: FieldColumn,
    origin: f64,
    /// Up to here nothing is lost.
    offset: f64,
    /// What the curve goes by, from how much is left at which distance.
    scale: f64,
    mode: Mode,
}

/// A number a decay function is given, which JSON has or a text says.
fn number(key: &str, value: &Value) -> Result<f64> {
    let text = scalar_text(value).map_err(|_| failed_to_create(format!("[{key}] is not a number")))?;
    let number = text.trim().parse::<f64>().ok().filter(|n| n.is_finite());
    number.ok_or_else(|| failed_to_create(format!("For input string: \"{text}\"")))
}

/// A length of time in milliseconds.
fn millis(key: &str, value: &Value) -> Result<f64> {
    let text =
        scalar_text(value).map_err(|_| failed_to_create(format!("[{key}] is not a length of time")))?;
    let time = time_value(&format!("DecayFunctionParser.{key}"), &text);
    let time = time.map_err(failed_to_create)?;
    Ok(time.map_or(-1.0, |time| time.as_nanos() as f64 / 1e6))
}

impl Building<'_> {
    pub(super) fn decay(&self, curve: Curve, body: &Map<String, Value>) -> Result<Decay> {
        let (mut about, mut mode) = (None, Mode::Min);
        for (key, value) in body {
            match value {
                Value::Object(options) => about = Some((key, options)),
                Value::Null => {}
                _ if key == "multi_value_mode" => mode = Mode::parse(&scalar_text(value)?)?,
                _ => return Err(unreadable("malformed score function score parameters.")),
            }
        }
        let Some((name, given)) = about else {
            return Err(unreadable("malformed score function score parameters."));
        };
        let field = self.field_column(name)?.ok_or_else(|| unreadable(format!("unknown field [{name}]")))?;
        if field.is_point() {
            return Err(not_yet(format!("a decay function on the geo_point field [{name}]")));
        }
        if !field.is_number() {
            return Err(failed_to_create(format!(
                "field [{name}] is of type [{}], but only numeric types are supported.",
                self.type_name(name)
            )));
        }
        for (key, _) in given {
            if !["origin", "scale", "offset", "decay"].contains(&key.as_str()) {
                let why = format!("parameter [{key}] not supported!");
                return Err(ruskdb_common::Problem::bad("parse_exception", why).into());
            }
        }
        let options = Options::of("function_score", given);
        let missing = |why: &str| ruskdb_common::Problem::bad("parse_exception", why);
        let (origin, scale, offset) = if field.is_date() {
            let scale =
                options.get("scale").ok_or_else(|| missing("[scale] must be set for date fields."))?;
            let now = Value::from("now");
            let origin = options.get("origin").unwrap_or(&now);
            let offset = options.get("offset").map_or(Ok(0.0), |offset| millis("offset", offset))?;
            (self.moment(name, origin)?, millis("scale", scale)?, offset)
        } else {
            let both = options.get("scale").zip(options.get("origin"));
            let (scale, origin) =
                both.ok_or_else(|| missing("both [scale] and [origin] must be set for numeric fields."))?;
            let offset = options.get("offset").map_or(Ok(0.0), |offset| number("offset", offset))?;
            (number("origin", origin)?, number("scale", scale)?, offset)
        };
        let left = options.get("decay").map_or(Ok(0.5), |decay| number("decay", decay))?;
        let wrong = |why: &str| Err(failed_to_create(format!("function_score : {why}")));
        if scale <= 0.0 {
            return wrong("scale must be > 0.0.");
        }
        if left <= 0.0 || left >= 1.0 {
            return wrong("decay must be in the range [0..1].");
        }
        if offset < 0.0 {
            return wrong("offset must be > 0.0");
        }
        let scale = match curve {
            Curve::Gauss => 0.5 * scale * scale / left.ln(),
            Curve::Exp => left.ln() / scale,
            Curve::Linear => scale / (1.0 - left),
        };
        Ok(Decay { curve, field, origin, offset, scale, mode })
    }

    /// The moment `value` says, or the first one of the time it says, in
    /// milliseconds.
    fn moment(&self, name: &str, value: &Value) -> Result<f64> {
        let field = self.index.mapper.mapped(name);
        let field = field.ok_or_else(|| unreadable(format!("unknown field [{name}]")))?;
        Ok(dates::beginning(field, value, self.now)?.div_euclid(1_000_000) as f64)
    }
}

impl fmt::Display for Decay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Function for field {}:", self.field.name)
    }
}

impl Decay {
    fn at(&self, distance: f64) -> f64 {
        match self.curve {
            Curve::Gauss => (0.5 * distance * distance / self.scale).exp(),
            Curve::Exp => (self.scale * distance).exp(),
            Curve::Linear => f64::max(0.0, (self.scale - distance) / self.scale),
        }
    }

    pub fn on(&self, segment: &SegmentReader) -> tantivy::Result<DecayHere> {
        let numbers = Numbers::on(&self.field, segment)?;
        Ok(DecayHere { decay: self.clone(), numbers, read: Vec::new() })
    }
}

pub(super) struct DecayHere {
    decay: Decay,
    numbers: Numbers,
    read: Vec<f64>,
}

impl DecayHere {
    /// A document without a value is as good as at the origin.
    pub fn value(&mut self, doc: DocId) -> f64 {
        self.numbers.read(doc, &mut self.read);
        let Decay { origin, offset, mode, .. } = self.decay;
        self.read.iter_mut().for_each(|n| *n = f64::max(0.0, (*n - origin).abs() - offset));
        mode.of(&mut self.read).map_or(1.0, |distance| self.decay.at(distance))
    }

    /// How that comes about.
    pub fn formula(&mut self, doc: DocId) -> String {
        self.numbers.read(doc, &mut self.read);
        let Decay { curve, origin, offset, scale, mode, .. } = self.decay;
        let distance = |n: &f64| {
            format!(
                "Math.max(Math.abs({}(=doc value) - {}(=origin))) - {}(=offset), 0)",
                java_double(*n),
                java_double(origin),
                java_double(offset)
            )
        };
        let each: Vec<String> = self.read.iter().map(distance).collect();
        let mode = format!("{mode:?}").to_uppercase();
        let distance = if each.is_empty() { "0.0".into() } else { format!("{mode}[{}]", each.join(", ")) };
        let scale = java_double(scale.abs());
        match curve {
            Curve::Gauss => format!("exp(-0.5*pow({distance},2.0)/{scale})"),
            Curve::Exp => format!("exp(- {distance} * {scale})"),
            Curve::Linear => format!("max(0.0, (({scale} - {distance})/{scale})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Mode;

    #[test]
    fn one_distance_of_several() {
        let of = |mode: &str, all: &[f64]| Mode::parse(mode).unwrap().of(&mut all.to_vec());
        for (mode, wanted) in [("min", 1.0), ("max", 9.0), ("avg", 4.0), ("sum", 16.0), ("median", 3.0)] {
            assert_eq!(of(mode, &[9.0, 1.0, 2.0, 4.0]), Some(wanted), "{mode}");
            assert_eq!(of(mode, &[7.0]), Some(7.0));
            assert_eq!(of(mode, &[]), None);
        }
        assert_eq!(of("median", &[9.0, 1.0, 2.0]), Some(2.0));
        assert!(Mode::parse("some").is_err());
    }
}
