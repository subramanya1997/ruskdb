//! `field_value_factor`: what a field says is what a document counts for.

use std::fmt;

use ruskdb_common::{Problem, Result};
use tantivy::{DocId, SegmentReader};

use super::numbers::{FieldColumn, Numbers};
use crate::aggs::java_double;
use crate::query::Building;
use crate::query::options::{Options, failed_to_create, illegal, unreadable};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Modifier {
    None,
    Log,
    Log1p,
    Log2p,
    Ln,
    Ln1p,
    Ln2p,
    Square,
    Sqrt,
    Reciprocal,
}

impl Modifier {
    fn parse(name: &str) -> Result<Self> {
        Ok(match name.to_ascii_uppercase().as_str() {
            "NONE" => Self::None,
            "LOG" => Self::Log,
            "LOG1P" => Self::Log1p,
            "LOG2P" => Self::Log2p,
            "LN" => Self::Ln,
            "LN1P" => Self::Ln1p,
            "LN2P" => Self::Ln2p,
            "SQUARE" => Self::Square,
            "SQRT" => Self::Sqrt,
            "RECIPROCAL" => Self::Reciprocal,
            other => {
                return Err(illegal(format!(
                    "No enum constant org.elasticsearch.common.lucene.search.function.FieldValueFactorFunction.\
                     Modifier.{other}"
                )));
            }
        })
    }

    fn apply(self, n: f64) -> f64 {
        match self {
            Self::None => n,
            Self::Log => n.log10(),
            Self::Log1p => (n + 1.0).log10(),
            Self::Log2p => (n + 2.0).log10(),
            Self::Ln => n.ln(),
            Self::Ln1p => n.ln_1p(),
            Self::Ln2p => (n + 2.0).ln(),
            Self::Square => n * n,
            Self::Sqrt => n.sqrt(),
            Self::Reciprocal => 1.0 / n,
        }
    }

    fn name(self) -> String {
        format!("{self:?}").to_lowercase()
    }
}

#[derive(Debug, Clone)]
pub(super) struct Factor {
    name: String,
    /// None if the field is not mapped.
    field: Option<FieldColumn>,
    factor: f64,
    modifier: Modifier,
    missing: Option<f64>,
}

impl Building<'_> {
    pub(super) fn field_value_factor(&self, options: &Options<'_>) -> Result<Factor> {
        for (key, value) in options.iter() {
            if value.is_array() {
                let clause = options.clause;
                return Err(unreadable(format!("[{clause}] field [{key}] does not support lists of values")));
            }
            if !["field", "factor", "modifier", "missing"].contains(&key.as_str()) {
                return Err(unreadable(format!("{} query does not support [{key}]", options.clause)));
            }
        }
        let name = options.text("field")?;
        let name =
            name.ok_or_else(|| unreadable(format!("[{}] required field 'field' missing", options.clause)))?;
        let field = self.field_column(&name)?;
        if field.as_ref().is_some_and(|field| !field.is_number()) {
            return Err(failed_to_create(format!("field [{name}] is not a field of numbers")));
        }
        let modifier = options.text("modifier")?;
        Ok(Factor {
            name,
            field,
            factor: f64::from(options.float("factor")?.unwrap_or(1.0)),
            modifier: modifier.map_or(Ok(Modifier::None), |name| Modifier::parse(&name))?,
            missing: options.number("missing")?,
        })
    }
}

impl fmt::Display for Factor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let missing = self.missing.map(|n| format!("?:{}", java_double(n))).unwrap_or_default();
        let (modifier, factor) = (self.modifier.name(), java_double(self.factor));
        write!(f, "field value function: {modifier}(doc['{}'].value{missing} * factor={factor})", self.name)
    }
}

impl Factor {
    pub fn on(&self, segment: &SegmentReader) -> tantivy::Result<FactorHere> {
        let numbers = self.field.as_ref().map(|field| Numbers::on(field, segment)).transpose()?;
        Ok(FactorHere { factor: self.clone(), numbers, read: Vec::new() })
    }
}

impl Factor {
    /// Whether a script makes the numbers.
    pub fn is_made(&self) -> bool {
        self.field.as_ref().is_some_and(FieldColumn::is_made)
    }
}

pub(super) struct FactorHere {
    factor: Factor,
    numbers: Option<Numbers>,
    read: Vec<f64>,
}

impl FactorHere {
    pub fn value(&mut self, doc: DocId) -> Result<f64, Problem> {
        let Factor { name, factor, modifier, missing, .. } = &self.factor;
        if let Some(numbers) = &mut self.numbers {
            numbers.read(doc, &mut self.read);
        }
        let smallest = self.read.iter().copied().reduce(f64::min);
        let Some(value) = smallest.or(*missing) else {
            return Err(match self.numbers {
                Some(_) => {
                    Problem::bad("illegal_argument_exception", format!("Missing value for field [{name}]"))
                }
                None => Problem::new(
                    500,
                    "exception",
                    format!("Unable to find a field mapper for field [{name}]. No 'missing' value defined."),
                ),
            });
        };
        let result = modifier.apply(value * factor);
        if result < 0.0 {
            let advice = match modifier {
                Modifier::Ln => "; consider using ln1p or ln2p instead of ln to avoid negative scores",
                Modifier::Log => "; consider using log1p or log2p instead of log to avoid negative scores",
                _ => "",
            };
            return Err(Problem::bad(
                "illegal_argument_exception",
                format!(
                    "field value function must not produce negative scores, but got: [{}] for field value: \
                     [{}]{advice}",
                    java_double(result),
                    java_double(value)
                ),
            ));
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::Modifier;

    #[test]
    fn modifiers() {
        for (name, wanted) in [
            ("none", 4.0),
            ("LOG", 0.60206),
            ("log1p", 0.69897),
            ("log2p", 0.778151),
            ("ln", 1.386294),
            ("ln1p", 1.609438),
            ("ln2p", 1.791759),
            ("square", 16.0),
            ("sqrt", 2.0),
            ("reciprocal", 0.25),
        ] {
            let given = Modifier::parse(name).unwrap().apply(4.0);
            assert!((given - wanted).abs() < 1e-6, "{name}: {given}");
        }
        assert!(Modifier::parse("cube").is_err());
    }
}
