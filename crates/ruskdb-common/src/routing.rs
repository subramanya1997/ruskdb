//! Where Elasticsearch would keep a document among the shards of its index.
//!
//! Here an index has no shards: how its data is split up follows from when it
//! came. But a document that was written with a routing value is not found
//! without it if that leads to another shard, and callers may count on that.

use crate::{IndexConfig, Problem};

/// What an index makes of the routing values its documents come with.
#[derive(Debug, Clone)]
pub struct Routing {
    index: String,
    /// Whether documents may only be named together with one.
    required: bool,
    shards: u32,
}

impl Routing {
    pub fn of(config: &IndexConfig) -> Self {
        let shards = config.number("number_of_shards").and_then(|n| u32::try_from(n).ok());
        let options = config.mapping.options.get("_routing");
        let required = options.and_then(|options| options.get("required"));
        Self {
            index: config.name.clone(),
            required: required.is_some_and(|required| required == true || required == "true"),
            shards: shards.unwrap_or(1).max(1),
        }
    }

    /// Whether it can make a difference which value is given.
    pub fn matters(&self) -> bool {
        self.shards > 1
    }

    /// The number of the shard for a document.
    fn shard(&self, id: &str, routing: Option<&str>) -> i64 {
        let hash = murmur3(routing.unwrap_or(id)) as i32;
        i64::from(hash).rem_euclid(self.shards.into())
    }

    /// Whether looking with the value `given` leads to a document that was
    /// written with the value `kept`.
    pub fn leads_to(&self, id: &str, kept: Option<&str>, given: Option<&str>) -> bool {
        kept == given || !self.matters() || self.shard(id, kept) == self.shard(id, given)
    }

    /// Refuses to name a document without a value if there has to be one.
    pub fn check(&self, id: &str, given: Option<&str>) -> Result<(), Problem> {
        if !self.required || given.is_some() {
            return Ok(());
        }
        let reason = format!("routing is required for [{}]/[{id}]", self.index);
        let problem = Problem::bad("routing_missing_exception", reason);
        Err(problem.with("index_uuid", "_na_").with("index", self.index.as_str()))
    }
}

/// The 32-bit hash of the UTF-16 code units of a text, low bytes first.
fn murmur3(text: &str) -> u32 {
    let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mix = |k: u32| k.wrapping_mul(0xcc9e_2d51).rotate_left(15).wrapping_mul(0x1b87_3593);
    let mut blocks = bytes.chunks_exact(4);
    let mut hash = 0u32;
    for block in &mut blocks {
        hash ^= mix(u32::from_le_bytes([block[0], block[1], block[2], block[3]]));
        hash = hash.rotate_left(13).wrapping_mul(5).wrapping_add(0xe654_6b64);
    }
    let rest = blocks.remainder().iter().rev().fold(0, |rest, byte| rest << 8 | u32::from(*byte));
    hash ^= mix(rest);
    hash ^= bytes.len() as u32;
    hash = (hash ^ hash >> 16).wrapping_mul(0x85eb_ca6b);
    hash = (hash ^ hash >> 13).wrapping_mul(0xc2b2_ae35);
    hash ^ hash >> 16
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Mapping;

    fn routing(settings: &[(&str, &str)]) -> Routing {
        let settings = settings.iter().map(|(name, value)| (name.to_string(), (*value).into())).collect();
        Routing::of(&IndexConfig { settings, ..Default::default() })
    }

    #[test]
    fn values_decide_where_a_document_is() {
        let one = routing(&[]);
        assert!(!one.matters() && one.leads_to("1", Some("5"), None));
        let five = routing(&[("number_of_shards", "5")]);
        assert!(five.matters());
        // Asked of Elasticsearch: which of the documents 0 to 39, each routed
        // by an r and its number, it finds without that.
        let is_found = |n: &u32| five.leads_to(&n.to_string(), Some(&format!("r{n}")), None);
        let found: Vec<u32> = (0..40).filter(is_found).collect();
        assert_eq!(found, [2, 3, 6, 7, 8, 26, 39]);
        assert!(!five.leads_to("1", Some("5"), None));
        assert!(five.leads_to("1", Some("5"), Some("5")));
        assert!(routing(&[("number_of_shards", "0")]).leads_to("1", Some("5"), None));
    }

    #[test]
    fn values_may_be_required() {
        let mapping = Mapping::from_request(&json!({ "_routing": { "required": true } })).unwrap();
        let routing = Routing::of(&IndexConfig { name: "logs".into(), mapping, ..Default::default() });
        assert!(routing.check("1", Some("a")).is_ok());
        assert_eq!(routing.check("1", None).unwrap_err().reason, "routing is required for [logs]/[1]");
    }
}
