//! What the id of a scroll or of a point in time holds.
//!
//! No node keeps a search that goes on. Its id says which versions of which
//! indexes it is about, and for a scroll also what was asked and how far it
//! has come, so any node can go on with it. It is signed with a secret of the
//! cluster, so what is in it need not be doubted again.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use ruskdb_common::{Error, Problem, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;

use crate::ranking::{PLACE_BITS, SortValue};
use crate::request::{Params, SearchRequest, SortKey, TrackTotal};

/// Letters in an id. Clients send it with every request.
const MAX_ID_LEN: usize = 1 << 20;
/// What an id may unpack to.
const MAX_UNPACKED: usize = 16 << 20;
/// Indexes one context may be about.
const MAX_INDEXES: usize = 10_000;

const POINT_IN_TIME: u8 = b'p';
const SCROLL: u8 = b's';

/// The type of the error for a context that is not there, or not any more.
pub(crate) const MISSING: &str = "search_context_missing_exception";

/// Bytes of the signature that are used.
const SIGNATURE: usize = 16;

/// What ids are signed with.
pub(crate) type Secret = [u8; 32];

fn signature(secret: &Secret, kind: u8, packed: &[u8]) -> Hmac<Sha256> {
    let mut signature = Hmac::<Sha256>::new_from_slice(secret).expect("keys of any length will do");
    signature.update(&[kind]);
    signature.update(packed);
    signature
}

/// An index as it was at a version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct HeldIndex {
    pub name: String,
    pub uuid: String,
    pub version: u64,
    /// What an alias leaves of it.
    pub filter: Option<Value>,
}

/// The indexes of a search that goes on. Times are in milliseconds since
/// the epoch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Context {
    /// Tells it from every other.
    pub key: String,
    pub opened: u64,
    /// When it may no longer be used.
    pub until: u64,
    /// How long its versions are pinned; zero if they are not.
    pub pinned: u64,
    pub indexes: Vec<HeldIndex>,
}

/// A scroll after some of its pages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Scroll {
    pub context: Context,
    /// What `now` stood for when it began, in nanoseconds.
    pub now: i64,
    pub body: Value,
    pub params: Params,
    /// By index: what a name stood for when it began.
    pub indices_boost: Vec<(String, f32)>,
    pub total: u64,
    pub max_score: Option<f32>,
    pub pages: u64,
    /// What the last hit was ranked by. `None` once there are no more.
    pub after: Option<Vec<SortValue>>,
}

/// The kind, the signature and the content, compressed.
fn pack(kind: u8, content: &impl Serialize, secret: &Secret) -> Result<String> {
    let json = serde_json::to_vec(content).map_err(Error::internal)?;
    let packed = zstd::bulk::compress(&json, 1).map_err(Error::internal)?;
    let signature = signature(secret, kind, &packed).finalize().into_bytes();
    let id = URL_SAFE_NO_PAD.encode([&[kind], &signature[..SIGNATURE], &packed].concat());
    match json.len() > MAX_UNPACKED || id.len() > MAX_ID_LEN {
        true => Err(Error::invalid(format!(
            "the search is too large to go on with: what has to be kept of it takes {} bytes, and an id has room \
             for {MAX_ID_LEN}",
            id.len()
        ))),
        false => Ok(id),
    }
}

fn unpack<T: DeserializeOwned>(kind: u8, id: &str, secret: &Secret) -> Option<T> {
    if id.len() > MAX_ID_LEN {
        return None;
    }
    let id = URL_SAFE_NO_PAD.decode(id).ok()?;
    let (found, signed) = id.split_first()?;
    if *found != kind {
        return None;
    }
    let (signed, packed) = signed.split_at_checked(SIGNATURE)?;
    signature(secret, kind, packed).verify_truncated_left(signed).ok()?;
    // Refuses to unpack more than this.
    let json = zstd::bulk::decompress(packed, MAX_UNPACKED).ok()?;
    serde_json::from_slice(&json).ok()
}

impl Context {
    pub fn to_id(&self, secret: &Secret) -> Result<String> {
        pack(POINT_IN_TIME, self, secret)
    }

    pub fn from_id(id: &str, secret: &Secret) -> Result<Self> {
        unpack(POINT_IN_TIME, id, secret).ok_or_else(|| Error::invalid("Cannot parse point in time id"))
    }

    /// The context of a point in time or a scroll.
    pub fn of_either(id: &str, secret: &Secret) -> Result<Self> {
        Self::from_id(id, secret).or_else(|_| Ok(Scroll::from_id(id, secret)?.context))
    }

    pub fn check(&self) -> Result<()> {
        match self.indexes.len() > MAX_INDEXES {
            true => Err(Error::invalid(format!("a context may hold at most {MAX_INDEXES} indexes"))),
            false => Ok(()),
        }
    }

    /// What to say of an index that has gone.
    pub fn gone(&self) -> Problem {
        Problem::new(404, MISSING, format!("No search context found for id [{}]", self.key))
    }

    /// The error for a context that has ended, or whose indexes have.
    pub fn missing(&self) -> Error {
        let cause = self.gone();
        match self.indexes.first() {
            Some(index) => cause.in_search(&index.name, &index.uuid).into(),
            None => cause.into(),
        }
    }
}

impl Scroll {
    pub fn to_id(&self, secret: &Secret) -> Result<String> {
        pack(SCROLL, self, secret)
    }

    pub fn from_id(id: &str, secret: &Secret) -> Result<Self> {
        unpack(SCROLL, id, secret).ok_or_else(|| Error::invalid("Cannot parse scroll id"))
    }
}

/// How the pages of a scroll are ranked: like the search it began with, and
/// then by place, so that every hit has one position.
pub(crate) struct Pages {
    pub request: SearchRequest,
    /// Sort values that nobody asked for, at the end.
    hidden: usize,
    /// Places were asked for, which do not tell indexes apart.
    places: bool,
    /// The score every hit has.
    score: Option<f32>,
}

impl Pages {
    pub fn of(mut request: SearchRequest) -> Self {
        let place = |descending| SortKey::by("_shard_doc", descending);
        let mut sort = std::mem::take(&mut request.sort);
        let places = matches!(&sort[..], [only] if only.field == "_doc");
        let alike = request.is_match_all() && request.indices_boost.is_empty();
        let (hidden, score) = match &sort[..] {
            [] if alike => {
                sort = vec![place(false)];
                (1, Some(1.0))
            }
            [] => {
                sort = vec![SortKey::by("_score", true), place(false)];
                // The best score is known only if all are looked at.
                request.track_scores = true;
                (2, None)
            }
            [only] if places => {
                sort = vec![place(only.descending)];
                (0, None)
            }
            keys if keys.iter().any(|key| key.field == "_shard_doc") => (0, None),
            _ => {
                sort.push(place(false));
                (1, None)
            }
        };
        request.sort = sort;
        // Slices by place go together only if they are of the same state of
        // the index, which each scroll takes for itself.
        if let Some(slice) = &mut request.slice
            && matches!(slice.field.as_deref(), None | Some("_seq_no"))
        {
            slice.field = Some("_id".into());
        }
        Self { request, hidden, places, score }
    }

    /// For the pages after the first: what does not change is known.
    pub fn later(mut self) -> Self {
        self.request.track_total = TrackTotal::No;
        self.request.aggs = None;
        self.request.suggest = None;
        self
    }

    /// Makes hits look as if nothing had been added.
    pub fn restore(&self, hits: &mut [crate::response::Hit]) {
        for hit in hits {
            hit.sort.truncate(hit.sort.len().saturating_sub(self.hidden));
            if let (true, Some(place)) = (self.places, hit.sort.first_mut()) {
                *place = Value::from(place.as_u64().unwrap_or(0) % (1 << PLACE_BITS));
            }
            if self.score.is_some() {
                hit.score = self.score;
            }
        }
    }

    pub fn score(&self) -> Option<f32> {
        self.score
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SECRET: Secret = [7; 32];

    fn scroll() -> Scroll {
        let index = |filter| HeldIndex { name: "logs".into(), uuid: "u".into(), version: 7, filter };
        Scroll {
            context: Context {
                key: "k".into(),
                opened: 1,
                until: 2,
                pinned: 0,
                indexes: vec![index(None), index(Some(json!({ "term": { "a": "b" } })))],
            },
            now: 1_700_000_000_000_000_000,
            body: json!({ "query": { "match": { "title": "sch\u{f6}n" } } }),
            params: Params::new([("size".to_string(), "3".to_string())]),
            indices_boost: vec![("logs".into(), 1.5)],
            total: 12,
            max_score: Some(1.1),
            pages: 1,
            after: Some(vec![
                SortValue::Double(f64::INFINITY),
                SortValue::Score(0.1),
                SortValue::Text("x".into()),
                SortValue::Ip("::1".parse().unwrap()),
                SortValue::Missing,
                SortValue::Unsigned(u64::MAX),
                SortValue::Long(i64::MIN),
            ]),
        }
    }

    #[test]
    fn ids_hold_everything() {
        let scroll = scroll();
        let (id, of_context) = (scroll.to_id(&SECRET).unwrap(), scroll.context.to_id(&SECRET).unwrap());
        assert_eq!(Context::of_either(&id, &SECRET), Ok(scroll.context.clone()));
        assert_eq!(Context::of_either(&of_context, &SECRET), Ok(scroll.context.clone()));
        assert_eq!(Scroll::from_id(&id, &SECRET), Ok(scroll));
    }

    #[test]
    fn what_is_no_id_is_refused() {
        let id = scroll().to_id(&SECRET).unwrap();
        // One kind is not taken for the other, nor that of another cluster.
        assert!(Context::from_id(&id, &SECRET).is_err());
        assert!(Scroll::from_id(&id, &[8; 32]).is_err());
        let bytes = URL_SAFE_NO_PAD.decode(&id).unwrap();
        for place in 0..bytes.len() {
            let mut other = bytes.clone();
            other[place] ^= 1 << (place % 8);
            assert!(Scroll::from_id(&URL_SAFE_NO_PAD.encode(other), &SECRET).is_err(), "{place}");
            assert!(Scroll::from_id(&URL_SAFE_NO_PAD.encode(&bytes[..place]), &SECRET).is_err());
        }
        let as_the_other = [&[POINT_IN_TIME], &bytes[1..]].concat();
        assert!(Context::from_id(&URL_SAFE_NO_PAD.encode(as_the_other), &SECRET).is_err());
        for wrong in ["", "s", "abc", "\u{e4}", &id[..id.len() / 2], &format!("{id}A"), &"A".repeat(2 << 20)]
        {
            assert!(Scroll::from_id(wrong, &SECRET).is_err(), "{wrong:.20}");
        }
        let mut large = scroll();
        let mut state = 1u64;
        let noise = std::iter::repeat_with(|| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            char::from(b' ' + (state >> 58) as u8)
        });
        large.body = json!(noise.take(2 << 20).collect::<String>());
        assert!(large.to_id(&SECRET).unwrap_err().to_string().contains("too large"));
    }

    #[test]
    fn every_hit_has_one_position() {
        let order = |body: Value| {
            let pages = Pages::of(SearchRequest::from_json(&body).unwrap());
            let keys: Vec<String> = pages.request.sort.into_iter().map(|key| key.field).collect();
            (keys.join(","), pages.hidden)
        };
        assert_eq!(order(json!({})), ("_shard_doc".into(), 1));
        assert_eq!(order(json!({ "query": { "term": { "a": 1 } } })), ("_score,_shard_doc".into(), 2));
        assert_eq!(order(json!({ "sort": "_doc" })), ("_shard_doc".into(), 0));
        assert_eq!(order(json!({ "sort": ["a", "b"] })), ("a,b,_shard_doc".into(), 1));
        assert_eq!(order(json!({ "sort": ["a", "_shard_doc"] })), ("a,_shard_doc".into(), 0));
    }
}
