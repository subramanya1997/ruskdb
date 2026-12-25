//! What scripts call to compare vectors: plain numbers, not scores.

use crate::{Numbers, kernel};

/// The functions, by the names scripts know them by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Function {
    CosineSimilarity,
    DotProduct,
    L1Norm,
    L2Norm,
    Hamming,
}

impl Function {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "cosineSimilarity" => Self::CosineSimilarity,
            "dotProduct" => Self::DotProduct,
            "l1norm" => Self::L1Norm,
            "l2norm" => Self::L2Norm,
            "hamming" => Self::Hamming,
            _ => return None,
        })
    }

    /// Compares the vector of a script with that of a document. Vectors of
    /// bits are given in groups of eight; only `hamming`, and `l1norm` and
    /// `l2norm` by way of it, make sense of them, which the caller says with
    /// `bits`.
    pub fn call(self, query: &Numbers, document: &Numbers, bits: bool) -> Result<f64, String> {
        match (query, document) {
            (Numbers::Floats(query), Numbers::Floats(document)) => {
                same_dims(query.len(), document.len())?;
                match self {
                    Self::Hamming => Err("hamming distance is only supported for byte or bit vectors".into()),
                    _ => Ok(self.floats(query, document)),
                }
            }
            (Numbers::Bytes(query), Numbers::Bytes(document)) => {
                same_dims(query.len(), document.len())?;
                let document: Vec<u8> = document.iter().map(|n| *n as u8).collect();
                Ok(self.bytes(query, &document, bits))
            }
            // Numbers with decimals and a vector of bytes.
            (Numbers::Floats(query), Numbers::Bytes(document)) if !bits => {
                let document: Vec<f32> = document.iter().map(|n| f32::from(*n)).collect();
                self.call(&Numbers::Floats(query.clone()), &Numbers::Floats(document), false)
            }
            (Numbers::Bytes(query), Numbers::Floats(document)) => {
                let query: Vec<f32> = query.iter().map(|n| f32::from(*n)).collect();
                self.call(&Numbers::Floats(query), &Numbers::Floats(document.clone()), false)
            }
            _ => Err("vectors of bits can only be compared with vectors of bits".into()),
        }
    }

    fn floats(self, query: &[f32], document: &[f32]) -> f64 {
        let stored: Vec<u8> = document.iter().flat_map(|n| n.to_le_bytes()).collect();
        match self {
            Self::DotProduct => f64::from(kernel::dot_floats(query, &stored)),
            Self::L2Norm => f64::from(kernel::distance_floats(query, &stored)).sqrt(),
            Self::L1Norm => query.iter().zip(document).map(|(a, b)| f64::from((a - b).abs())).sum(),
            Self::CosineSimilarity => {
                let lengths = f64::from(kernel::squares(query)) * f64::from(kernel::squares(document));
                f64::from(kernel::dot_floats(query, &stored)) / lengths.sqrt()
            }
            Self::Hamming => unreachable!("refused by the caller"),
        }
    }

    fn bytes(self, query: &[i8], document: &[u8], bits: bool) -> f64 {
        let hamming = || f64::from(kernel::hamming(query, document));
        match self {
            Self::Hamming => hamming(),
            Self::L1Norm if bits => hamming(),
            Self::L2Norm if bits => hamming().sqrt(),
            Self::L1Norm => query
                .iter()
                .zip(document)
                .map(|(a, b)| f64::from((i16::from(*a) - i16::from(*b as i8)).abs()))
                .sum(),
            Self::L2Norm => f64::from(kernel::distance_bytes(query, document)).sqrt(),
            Self::DotProduct => f64::from(kernel::dot_bytes(query, document)),
            Self::CosineSimilarity => {
                let own = |bytes: &[u8]| -> f64 {
                    bytes.iter().map(|b| f64::from(i32::from(*b as i8) * i32::from(*b as i8))).sum()
                };
                let query_bytes: Vec<u8> = query.iter().map(|n| *n as u8).collect();
                f64::from(kernel::dot_bytes(query, document)) / (own(&query_bytes) * own(document)).sqrt()
            }
        }
    }
}

fn same_dims(query: usize, document: usize) -> Result<(), String> {
    if query == document {
        return Ok(());
    }
    Err(format!(
        "The query vector has a different number of dimensions [{query}] than the document vectors [{document}]."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn functions_compare_plain_numbers() {
        let floats = |numbers: &[f32]| Numbers::Floats(numbers.to_vec());
        let bytes = |numbers: &[i8]| Numbers::Bytes(numbers.to_vec());
        for (name, query, document, bits, wanted) in [
            ("dotProduct", floats(&[1.0, 2.0]), floats(&[3.0, 4.0]), false, 11.0),
            ("l1norm", floats(&[1.0, 2.0]), floats(&[3.0, -4.0]), false, 8.0),
            ("l2norm", floats(&[0.0, 0.0]), floats(&[3.0, 4.0]), false, 5.0),
            ("cosineSimilarity", floats(&[1.0, 0.0]), floats(&[3.0, 4.0]), false, 0.6),
            ("cosineSimilarity", bytes(&[1, 0]), bytes(&[3, 4]), false, 0.6),
            ("dotProduct", bytes(&[-128, 2]), bytes(&[127, 4]), false, -16248.0),
            ("l1norm", bytes(&[-128, 2]), bytes(&[127, 4]), false, 257.0),
            ("l2norm", bytes(&[0, 0]), bytes(&[3, 4]), false, 5.0),
            ("hamming", bytes(&[-1, 0]), bytes(&[1, 1]), false, 8.0),
            ("l2norm", bytes(&[-1, 0]), bytes(&[-16, 0]), true, 2.0),
            ("dotProduct", floats(&[0.5, 0.5]), bytes(&[3, 4]), false, 3.5),
        ] {
            let found = Function::parse(name).unwrap().call(&query, &document, bits).unwrap();
            assert!((found - wanted).abs() < 1e-6, "{name}: {found} instead of {wanted}");
        }
        assert!(Function::Hamming.call(&floats(&[1.0]), &floats(&[1.0]), false).is_err());
        assert!(Function::DotProduct.call(&floats(&[1.0]), &floats(&[1.0, 2.0]), false).is_err());
    }
}
