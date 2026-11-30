//! Deterministic synthetic log documents.
//!
//! Word frequencies follow a Zipf distribution, like natural text, so
//! posting-list lengths range from a handful of documents to a large
//! fraction of the index. The same seed always yields the same documents.

pub const LEVELS: [&str; 4] = ["info", "warn", "error", "debug"];
pub const SERVICES: [&str; 16] = [
    "api-gateway",
    "auth",
    "billing",
    "cart",
    "catalog",
    "checkout",
    "email",
    "inventory",
    "notifications",
    "orders",
    "payments",
    "recommendations",
    "search",
    "shipping",
    "users",
    "web",
];
const STATUSES: [i64; 8] = [200, 200, 200, 201, 204, 404, 500, 503];
const SYLLABLES: [&str; 24] = [
    "ka", "lo", "mi", "ne", "ru", "sa", "to", "vi", "ze", "ba", "che", "do", "fi", "gu", "ha", "jo", "ke",
    "lu", "ma", "ni", "po", "qui", "ra", "su",
];

pub struct LogGenerator {
    state: u64,
    vocabulary: Vec<String>,
    /// Cumulative Zipf weights over `vocabulary`.
    cumulative: Vec<f64>,
    next_timestamp_ms: i64,
    produced: u64,
}

impl LogGenerator {
    /// 2026-01-01T00:00:00Z in epoch milliseconds.
    pub const START_MS: i64 = 1_767_225_600_000;

    pub fn new(seed: u64) -> Self {
        Self::with_vocabulary(seed, 20_000)
    }

    pub fn with_vocabulary(seed: u64, words: usize) -> Self {
        let vocabulary: Vec<String> = (0..words).map(word).collect();
        let mut total = 0.0;
        let cumulative = (1..=words)
            .map(|rank| {
                total += 1.0 / rank as f64;
                total
            })
            .collect();
        Self {
            state: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            vocabulary,
            cumulative,
            next_timestamp_ms: Self::START_MS,
            produced: 0,
        }
    }

    fn next(&mut self) -> u64 {
        // xorshift64*
        self.state ^= self.state >> 12;
        self.state ^= self.state << 25;
        self.state ^= self.state >> 27;
        self.state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[(self.next() % items.len() as u64) as usize]
    }

    /// The word at a Zipf rank, most common first. Rank 0 is the commonest.
    pub fn word(&self, rank: usize) -> &str {
        &self.vocabulary[rank]
    }

    fn zipf_word(&mut self) -> &str {
        let target = self.unit() * self.cumulative[self.cumulative.len() - 1];
        let rank = self.cumulative.partition_point(|&c| c < target);
        &self.vocabulary[rank.min(self.vocabulary.len() - 1)]
    }

    /// How many documents have been produced.
    pub fn produced(&self) -> u64 {
        self.produced
    }

    /// The next document as one line of JSON. Timestamps advance by 1 to 3
    /// milliseconds per document, so documents arrive in time order.
    pub fn next_doc(&mut self) -> String {
        let words = 6 + (self.next() % 9) as usize;
        let mut message = String::with_capacity(words * 7);
        for i in 0..words {
            if i > 0 {
                message.push(' ');
            }
            let word = self.zipf_word().to_owned();
            message.push_str(&word);
        }
        let level = if self.unit() < 0.8 { "info" } else { self.pick(&LEVELS[1..]) };
        let service = self.pick(&SERVICES);
        let status = self.pick(&STATUSES);
        let latency = (-(1.0 - self.unit()).ln() * 40.0 * 100.0).round() / 100.0;
        let timestamp = self.next_timestamp_ms;
        self.next_timestamp_ms += 1 + (self.next() % 3) as i64;
        self.produced += 1;
        format!(
            r#"{{"ts":{timestamp},"level":"{level}","service":"{service}","status":{status},"latency_ms":{latency},"ok":{},"message":"{message}"}}"#,
            status < 400
        )
    }

    /// The next `n` documents.
    pub fn docs(&mut self, n: usize) -> Vec<String> {
        (0..n).map(|_| self.next_doc()).collect()
    }
}

/// A pronounceable pseudo-word, unique per index.
fn word(mut index: usize) -> String {
    let mut out = String::new();
    loop {
        out.push_str(SYLLABLES[index % SYLLABLES.len()]);
        index /= SYLLABLES.len();
        if index == 0 {
            break;
        }
        index -= 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn deterministic_per_seed() {
        assert_eq!(LogGenerator::new(7).docs(50), LogGenerator::new(7).docs(50));
        assert_ne!(LogGenerator::new(7).docs(50), LogGenerator::new(8).docs(50));
    }

    #[test]
    fn documents_are_valid_json_with_increasing_timestamps() {
        let mut generator = LogGenerator::new(1);
        let mut last = 0;
        for line in generator.docs(500) {
            let doc: serde_json::Value = serde_json::from_str(&line).unwrap();
            let ts = doc["ts"].as_i64().unwrap();
            assert!(ts > last);
            last = ts;
            assert!(LEVELS.contains(&doc["level"].as_str().unwrap()));
            assert!(SERVICES.contains(&doc["service"].as_str().unwrap()));
            assert_eq!(doc["ok"].as_bool().unwrap(), doc["status"].as_i64().unwrap() < 400);
        }
        assert_eq!(generator.produced(), 500);
    }

    #[test]
    fn vocabulary_is_unique_and_skewed() {
        let generator = LogGenerator::with_vocabulary(1, 5000);
        let unique: HashSet<&str> = (0..5000).map(|i| generator.word(i)).collect();
        assert_eq!(unique.len(), 5000);

        let mut generator = LogGenerator::with_vocabulary(3, 5000);
        let common = generator.word(0).to_owned();
        let rare = generator.word(4000).to_owned();
        let text = generator.docs(2000).join(" ");
        let count = |w: &str| text.split(|c: char| !c.is_alphanumeric()).filter(|t| *t == w).count();
        assert!(count(&common) > 20 * count(&rare).max(1));
    }
}
