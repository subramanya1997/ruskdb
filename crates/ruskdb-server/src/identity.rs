//! Who this node is, as told to clients.

use std::time::Instant;

use rand::Rng;
use ruskdb_metastore::now_ms;

#[derive(Debug)]
pub struct Identity {
    /// Made up when the node starts: nothing is kept that it would have to
    /// recognise itself by.
    pub id: String,
    pub name: String,
    pub host: String,
    /// The address that clients reach it at, if it is known.
    pub http_address: Option<String>,
    pub started: Instant,
    pub started_ms: u64,
}

/// As in Elasticsearch: 22 characters that are safe in URLs.
fn random_id() -> String {
    const SAFE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut random = rand::rng();
    // Not starting with a sign, which selects or excludes in lists of nodes.
    let first = SAFE[random.random_range(0..62)];
    std::iter::once(first)
        .chain((1..22).map(|_| SAFE[random.random_range(0..SAFE.len())]))
        .map(char::from)
        .collect()
}

fn host_name() -> String {
    let from_file = || std::fs::read_to_string("/etc/hostname").ok();
    let name = std::env::var("HOSTNAME").ok().or_else(from_file).unwrap_or_default();
    match name.trim() {
        "" => "localhost".into(),
        name => name.into(),
    }
}

impl Identity {
    pub fn new(name: &str, http_address: Option<String>) -> Self {
        Self {
            id: random_id(),
            name: name.to_string(),
            host: host_name(),
            http_address,
            started: Instant::now(),
            started_ms: now_ms(),
        }
    }

    /// Where it can be reached, as far as it knows.
    pub fn address(&self) -> &str {
        self.http_address.as_deref().unwrap_or("127.0.0.1")
    }

    /// The part of the address before the port.
    pub fn ip(&self) -> &str {
        let ip = self.http_address.as_deref().and_then(|address| address.rsplit_once(':')).map(|(ip, _)| ip);
        ip.unwrap_or("127.0.0.1")
    }
}
