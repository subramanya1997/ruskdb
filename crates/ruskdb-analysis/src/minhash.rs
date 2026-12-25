//! A signature of a text: the smallest hashes of its words. Similar texts
//! share many of them. The hashes are Lucene's, bit for bit.

use std::collections::BTreeSet;

use ruskdb_common::Result;

use crate::options::Options;
use crate::{Kind, Token, Tokens, bad};

pub(crate) struct MinHash {
    /// How many hash functions there are.
    hashes: usize,
    /// How many ranges the hashes are sorted into.
    buckets: usize,
    /// How many hashes each range keeps.
    kept: usize,
    /// Fill an empty range from the next one that is not.
    rotate: bool,
}

/// The upper and the lower half.
type Hash = (u64, u64);

impl MinHash {
    pub(crate) fn build(options: &Options) -> Result<Self> {
        let size = |key: &str, field: &str, default: i64| match options.number(key, default)? {
            size @ 1.. => Ok(size as usize),
            _ => Err(bad(format!("{field} must be greater than zero"))),
        };
        let hashes = size("hash_count", "hashCount", 1)?;
        let buckets = size("bucket_count", "bucketCount", 512)?;
        let kept = size("hash_set_size", "hashSetSize", 1)?;
        // Each hash function keeps all its ranges in memory.
        if hashes.saturating_mul(buckets).saturating_mul(kept) > 1 << 20 {
            return Err(bad("hash_count, bucket_count and hash_set_size ask for more than 1048576 hashes"));
        }
        Ok(Self { hashes, buckets, kept, rotate: options.flag("with_rotation", buckets > 1)? })
    }

    pub(crate) fn apply(&self, tokens: Tokens) -> Tokens {
        let mut list = Vec::new();
        let end = tokens.list.last().map_or(0, |token| token.end);
        for function in 0..self.hashes {
            for set in self.signature(function, &tokens.list) {
                for hash in set {
                    list.push(Token::new(self.text(function, hash), 0, 0, end, Kind::MinHash));
                }
            }
        }
        // All stand at the first position.
        Tokens { end: usize::from(!list.is_empty()), list, ..tokens }
    }

    fn signature(&self, function: usize, tokens: &[Token]) -> Vec<BTreeSet<Hash>> {
        let mut sets = vec![BTreeSet::new(); self.buckets];
        let width = (1u64 << 32).div_ceil(self.buckets as u64);
        let seed = murmur(&(function as u32).to_be_bytes());
        for token in tokens {
            let bytes: Vec<u8> = token.text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let hash = murmur(&bytes);
            let combine = |a: u64, b: u64| a.wrapping_mul(37).wrapping_add(b);
            let hash = (combine(hash.0, seed.0), combine(hash.1, seed.1));
            let set = &mut sets[((hash.0 >> 32) / width) as usize];
            if set.len() == self.kept {
                if set.last().is_some_and(|last| hash >= *last) {
                    continue;
                }
                set.pop_last();
            }
            set.insert(hash);
        }
        if self.rotate && self.kept == 1 {
            for at in 0..self.buckets {
                if sets[at].is_empty() {
                    let next =
                        (1..self.buckets).map(|n| (at + n) % self.buckets).find(|n| !sets[*n].is_empty());
                    sets[at] = next.map(|next| sets[next].clone()).unwrap_or_default();
                }
            }
        }
        sets
    }

    /// Writes the bits of the hash as characters.
    fn text(&self, function: usize, (upper, lower): Hash) -> String {
        let units = |n: u64| [(n >> 48) as u16, (n >> 32) as u16, (n >> 16) as u16, n as u16];
        let mut text = Vec::with_capacity(8);
        if self.hashes > 1 {
            text.extend([(function >> 16) as u16, function as u16]);
        }
        text.extend(units(upper));
        text.extend(&units(lower)[..if self.hashes > 1 { 2 } else { 4 }]);
        String::from_utf16_lossy(&text)
    }
}

/// MurmurHash3 with 128 bits and no seed.
fn murmur(bytes: &[u8]) -> Hash {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;
    let word = |bytes: &[u8]| bytes.iter().rev().fold(0u64, |word, byte| word << 8 | u64::from(*byte));
    let first = |k: u64| k.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
    let second = |k: u64| k.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
    let (mut a, mut b) = (0u64, 0u64);
    let blocks = bytes.chunks_exact(16);
    let rest = blocks.remainder();
    for block in blocks {
        a = (a ^ first(word(&block[..8]))).rotate_left(27).wrapping_add(b);
        a = a.wrapping_mul(5).wrapping_add(0x52dc_e729);
        b = (b ^ second(word(&block[8..]))).rotate_left(31).wrapping_add(a);
        b = b.wrapping_mul(5).wrapping_add(0x3849_5ab5);
    }
    let (low, high) = rest.split_at(rest.len().min(8));
    a ^= first(word(low)) ^ bytes.len() as u64;
    b ^= second(word(high)) ^ bytes.len() as u64;
    a = a.wrapping_add(b);
    b = b.wrapping_add(a);
    let mix = |mut n: u64| {
        n = (n ^ n >> 33).wrapping_mul(0xff51_afd7_ed55_8ccd);
        n = (n ^ n >> 33).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        n ^ n >> 33
    };
    (a, b) = (mix(a), mix(b));
    a = a.wrapping_add(b);
    b = b.wrapping_add(a);
    (b, a)
}
