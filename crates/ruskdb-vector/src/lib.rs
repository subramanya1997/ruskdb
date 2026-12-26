//! Vectors: how their numbers are held, and how close two of them are.
//!
//! Nothing here knows about documents or files. A [`Space`] says what the
//! vectors of a field are like; it checks and encodes them, and makes a
//! [`Scorer`] that compares one with many as they are stored.

mod kernel;
mod score;
mod text;
mod way;

pub use score::{Scorer, product_score};
pub use text::{decode, decode_query, encode};
pub use way::{Notation, Way};

/// What the numbers of a vector are held as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Element {
    /// 32 bits each.
    Float,
    /// The upper 16 bits of those.
    Bfloat16,
    /// Whole numbers from -128 to 127.
    Byte,
    /// Eight dimensions to a byte.
    Bit,
}

impl Element {
    pub const ALL: [Element; 4] = [Element::Byte, Element::Bfloat16, Element::Bit, Element::Float];

    pub fn name(self) -> &'static str {
        match self {
            Self::Float => "float",
            Self::Bfloat16 => "bfloat16",
            Self::Byte => "byte",
            Self::Bit => "bit",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|element| element.name() == name)
    }

    /// The least and the most dimensions a vector may have.
    pub fn dims(self) -> (usize, usize) {
        match self {
            Self::Bit => (8, 4096 * 8),
            _ => (1, 4096),
        }
    }

    /// Whether the numbers may have decimals.
    pub fn is_float(self) -> bool {
        matches!(self, Self::Float | Self::Bfloat16)
    }

    /// Bytes a vector takes.
    pub fn bytes(self, dims: usize) -> usize {
        match self {
            Self::Float => dims * 4,
            Self::Bfloat16 => dims * 2,
            Self::Byte => dims,
            Self::Bit => dims / 8,
        }
    }

    /// A vector of these numbers, which vectors of bytes and bits have to
    /// have in bytes.
    pub fn numbers(self, floats: Vec<f32>) -> Result<Numbers, String> {
        if self.is_float() {
            return Ok(Numbers::Floats(floats));
        }
        let refused = |why: String, at: usize| {
            let preview = preview(&Numbers::Floats(floats.clone()));
            Err(format!("element_type [{}] vectors only support {why} at dim [{at}];{preview}", self.name()))
        };
        for (at, number) in floats.iter().enumerate() {
            let shown = text::float(*number);
            if number.fract() != 0.0 {
                return refused(format!("non-decimal values but found decimal value [{shown}]"), at);
            }
            if !(-128.0..=127.0).contains(number) {
                return refused(format!("integers between [-128, 127] but found [{shown}]"), at);
            }
        }
        Ok(Numbers::Bytes(floats.into_iter().map(|n| n as i8).collect()))
    }
}

/// What makes two vectors similar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Similarity {
    L2Norm,
    Cosine,
    DotProduct,
    MaxInnerProduct,
}

impl Similarity {
    pub const ALL: [Similarity; 4] =
        [Similarity::L2Norm, Similarity::Cosine, Similarity::DotProduct, Similarity::MaxInnerProduct];

    pub fn name(self) -> &'static str {
        match self {
            Self::L2Norm => "l2_norm",
            Self::Cosine => "cosine",
            Self::DotProduct => "dot_product",
            Self::MaxInnerProduct => "max_inner_product",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|similarity| similarity.name() == name)
    }
}

/// The numbers of a vector as somebody gave them.
#[derive(Debug, Clone, PartialEq)]
pub enum Numbers {
    Floats(Vec<f32>),
    /// Of bytes, and of bits in groups of eight.
    Bytes(Vec<i8>),
}

/// A vector as it is stored.
#[derive(Debug, Clone, PartialEq)]
pub struct Encoded {
    pub bytes: Vec<u8>,
    /// Its length, where that is worth keeping: see
    /// [`Space::keeps_magnitudes`].
    pub magnitude: f32,
}

/// How far the square of the length of a vector may be from 1, and how far if
/// its numbers may have been rounded to 16 bits.
const UNIT_TOLERANCE: f32 = 1e-3;
const ROUNDED_UNIT_TOLERANCE: f32 = 2e-2;

impl Numbers {
    /// How many dimensions a vector of these has.
    pub fn dims(&self, element: Element) -> usize {
        match self {
            Self::Floats(floats) => floats.len(),
            Self::Bytes(bytes) if element == Element::Bit => bytes.len() * 8,
            Self::Bytes(bytes) => bytes.len(),
        }
    }
}

/// What all vectors of a field have in common.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Space {
    pub element: Element,
    pub similarity: Similarity,
    pub dims: usize,
}

impl Space {
    /// Bytes a stored vector takes.
    pub fn bytes(&self) -> usize {
        self.element.bytes(self.dims)
    }

    /// Whether the length of each vector is stored along with it, so that it
    /// does not have to be worked out for each comparison.
    pub fn keeps_magnitudes(&self) -> bool {
        self.similarity == Similarity::Cosine && self.element.is_float()
    }

    /// Whether vectors are stored with a length of 1. With so few bits a
    /// vector is rounded twice otherwise.
    fn keeps_units(&self) -> bool {
        self.similarity == Similarity::Cosine && self.element == Element::Bfloat16
    }

    /// Refuses numbers that cannot be compared, and says how long the vector
    /// is.
    pub fn check(&self, numbers: &Numbers) -> Result<f32, String> {
        let squares = match numbers {
            Numbers::Floats(floats) => {
                if let Some((at, number)) = floats.iter().enumerate().find(|(_, number)| !number.is_finite())
                {
                    let what = if number.is_nan() { "NaN" } else { "infinite" };
                    return Err(format!(
                        "element_type [{}] vectors do not support {what} values but found [{}] at dim [{at}];{}",
                        self.element.name(),
                        text::float(*number),
                        preview(numbers)
                    ));
                }
                kernel::squares(floats)
            }
            Numbers::Bytes(bytes) => bytes.iter().map(|n| f32::from(*n) * f32::from(*n)).sum(),
        };
        if self.element == Element::Bit {
            return Ok(0.0);
        }
        if !squares.is_finite() {
            return Err(format!(
                "NaN or Infinite magnitude detected, this usually means the vector values are too extreme to fit \
                 within a float.{}",
                preview(numbers)
            ));
        }
        let tolerance = match self.element {
            Element::Bfloat16 => ROUNDED_UNIT_TOLERANCE,
            _ => UNIT_TOLERANCE,
        };
        if self.similarity == Similarity::DotProduct
            && self.element.is_float()
            && (squares - 1.0).abs() > tolerance
        {
            return Err(format!(
                "The [dot_product] similarity can only be used with unit-length vectors.{}",
                preview(numbers)
            ));
        }
        if self.similarity == Similarity::Cosine && squares.sqrt() == 0.0 {
            return Err(format!(
                "The [cosine] similarity does not support vectors with zero magnitude.{}",
                preview(numbers)
            ));
        }
        Ok(squares.sqrt())
    }

    /// A vector as it is to be stored.
    pub fn encode(&self, numbers: &Numbers) -> Result<Encoded, String> {
        let magnitude = self.check(numbers)?;
        let bytes = match numbers {
            Numbers::Bytes(bytes) => bytes.iter().map(|n| *n as u8).collect(),
            Numbers::Floats(floats) if self.element == Element::Bfloat16 => {
                let factor = if self.keeps_units() { 1.0 / magnitude } else { 1.0 };
                floats.iter().flat_map(|n| bfloat16(n * factor).to_le_bytes()).collect()
            }
            Numbers::Floats(floats) => floats.iter().flat_map(|n| n.to_le_bytes()).collect(),
        };
        Ok(Encoded { bytes, magnitude })
    }

    /// The numbers of a stored vector.
    pub fn decode(&self, bytes: &[u8], magnitude: f32) -> Numbers {
        let factor = if self.keeps_units() { magnitude } else { 1.0 };
        match self.element {
            Element::Float => Numbers::Floats(floats(bytes).collect()),
            Element::Bfloat16 => Numbers::Floats(bfloats(bytes).map(|n| n * factor).collect()),
            Element::Byte | Element::Bit => Numbers::Bytes(bytes.iter().map(|b| *b as i8).collect()),
        }
    }

    /// Compares vectors with `query`, which has to be one of this space.
    pub fn scorer(&self, query: &Numbers) -> Result<Scorer, String> {
        Scorer::new(*self, self.similarity, query)
    }

    /// The same by another similarity than the one they are stored for.
    pub fn scorer_by(&self, similarity: Similarity, query: &Numbers) -> Result<Scorer, String> {
        Scorer::new(*self, similarity, query)
    }

    /// The least score of vectors that are at least this similar, which is
    /// said in the terms of the similarity: for `l2_norm`, the most distance.
    pub fn least_score(&self, similarity: f32) -> f32 {
        match (self.similarity, self.element) {
            (_, Element::Bit) => (self.dims as f32 - similarity) / self.dims as f32,
            (Similarity::L2Norm, _) => score::of_distance(similarity * similarity),
            (Similarity::Cosine, _) => (1.0 + similarity) / 2.0,
            (Similarity::DotProduct, Element::Byte) => score::of_byte_product(similarity, self.dims),
            (Similarity::DotProduct, _) => (1.0 + similarity) / 2.0,
            (Similarity::MaxInnerProduct, _) => score::of_product(similarity),
        }
    }
}

/// The start of a vector, for an error message.
fn preview(numbers: &Numbers) -> String {
    const SHOWN: usize = 5;
    let (shown, all): (Vec<String>, usize) = match numbers {
        Numbers::Floats(floats) => {
            (floats.iter().take(SHOWN).map(|n| text::float(*n)).collect(), floats.len())
        }
        Numbers::Bytes(bytes) => (bytes.iter().take(SHOWN).map(i8::to_string).collect(), bytes.len()),
    };
    let more = if all > SHOWN { ", ..." } else { "" };
    format!(" Preview of invalid vector: [{}{more}]", shown.join(", "))
}

/// The nearest number with 16 bits, the even one of two.
pub fn bfloat16(number: f32) -> u16 {
    let bits = number.to_bits();
    let (kept, rest) = ((bits >> 16) as u16, bits & 0xffff);
    let up = rest > 0x8000 || (rest == 0x8000 && kept & 1 == 1);
    // Beyond the largest there is infinity, as it should be.
    kept + u16::from(up)
}

/// Stored numbers of 32 bits.
pub(crate) fn floats(bytes: &[u8]) -> impl ExactSizeIterator<Item = f32> + '_ {
    bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Stored numbers of 16 bits.
pub(crate) fn bfloats(bytes: &[u8]) -> impl ExactSizeIterator<Item = f32> + '_ {
    bytes.chunks_exact(2).map(|b| f32::from_bits(u32::from(u16::from_le_bytes([b[0], b[1]])) << 16))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space(element: Element, similarity: Similarity, dims: usize) -> Space {
        Space { element, similarity, dims }
    }

    #[test]
    fn numbers_come_back_as_they_were_stored() {
        let numbers = Numbers::Floats(vec![1.5, -2.25, 3.1, 0.4]);
        for similarity in [Similarity::L2Norm, Similarity::Cosine, Similarity::MaxInnerProduct] {
            let space = space(Element::Float, similarity, 4);
            let Encoded { bytes, magnitude } = space.encode(&numbers).unwrap();
            assert_eq!(bytes.len(), space.bytes());
            assert_eq!(space.decode(&bytes, magnitude), numbers);
        }
        // 0.1, 0.2 and 0.3 with a length of 1 and 16 bits each.
        let space = space(Element::Bfloat16, Similarity::Cosine, 3);
        let Encoded { bytes, magnitude } = space.encode(&Numbers::Floats(vec![0.1, 0.2, 0.3])).unwrap();
        let Numbers::Floats(back) = space.decode(&bytes, magnitude) else { panic!() };
        for (number, wanted) in back.iter().zip([0.10011858, 0.20023715, 0.29962495]) {
            assert!((number - wanted).abs() < 1e-7);
        }
    }

    #[test]
    fn halves_are_rounded_to_even() {
        for (number, bits) in [
            (1.0, 0x3f80),
            (f32::from_bits(0x3f80_8000), 0x3f80),
            (f32::from_bits(0x3f81_8000), 0x3f82),
            (f32::from_bits(0x3f80_8001), 0x3f81),
            (f32::MAX, 0x7f80),
            (-0.0, 0x8000),
        ] {
            assert_eq!(bfloat16(number), bits, "{number}");
        }
    }

    #[test]
    fn what_cannot_be_compared_is_refused() {
        let check = |similarity, floats: &[f32]| {
            space(Element::Float, similarity, floats.len()).check(&Numbers::Floats(floats.to_vec()))
        };
        assert_eq!(
            check(Similarity::L2Norm, &[1.0, f32::NAN]).unwrap_err(),
            "element_type [float] vectors do not support NaN values but found [NaN] at dim [1]; Preview of \
             invalid vector: [1.0, NaN]"
        );
        assert!(
            check(Similarity::MaxInnerProduct, &[f32::NEG_INFINITY]).unwrap_err().contains("[-Infinity]")
        );
        assert_eq!(
            check(Similarity::Cosine, &[0.0; 7]).unwrap_err(),
            "The [cosine] similarity does not support vectors with zero magnitude. Preview of invalid vector: \
             [0.0, 0.0, 0.0, 0.0, 0.0, ...]"
        );
        assert!(check(Similarity::Cosine, &[1e30, 1e30]).unwrap_err().ends_with("[1.0E30, 1.0E30]"));
        assert!(check(Similarity::DotProduct, &[1.001, 0.0]).is_err());
        assert!(check(Similarity::DotProduct, &[1.0001, 0.0]).is_ok());
        let rounded = Space { element: Element::Bfloat16, similarity: Similarity::DotProduct, dims: 2 };
        let check_rounded = |x: f32| rounded.check(&Numbers::Floats(vec![x, 0.0]));
        assert!([0.991, 1.0, 1.009].into_iter().all(|x| check_rounded(x).is_ok()));
        assert!([0.989, 1.011].into_iter().all(|x| check_rounded(x).is_err()));
        assert_eq!(check(Similarity::L2Norm, &[3.0, 4.0]), Ok(5.0));
        let bits = space(Element::Bit, Similarity::L2Norm, 16);
        assert!(bits.check(&Numbers::Bytes(vec![0, 0])).is_ok());
    }
}
