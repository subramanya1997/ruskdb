//! `fingerprint` and `community_id`: short names for what documents say.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ruskdb_extract::{Ends, Flow as Traffic, protocol};
use sha2::Digest;

use super::convert::read_ip;
use super::{Made, Processor};
use crate::config::{Options, wrong};
use crate::document::Document;
use crate::error::{Result, illegal};
use crate::path::Path;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::value::Value;

const METHODS: [(&str, Method); 5] = [
    ("MD5", |bytes| <md5::Md5 as md5::Digest>::digest(bytes).to_vec()),
    ("SHA-1", |bytes| sha1::Sha1::digest(bytes).to_vec()),
    ("SHA-256", |bytes| sha2::Sha256::digest(bytes).to_vec()),
    ("SHA-512", |bytes| sha2::Sha512::digest(bytes).to_vec()),
    ("MurmurHash3", |bytes| murmur(bytes).to_vec()),
];

type Method = fn(&[u8]) -> Vec<u8>;

#[derive(Debug)]
struct Fingerprint {
    fields: Vec<Path>,
    target: Path,
    salt: String,
    method: Method,
    ignore_missing: bool,
}

pub fn fingerprint(options: &mut Options, _: &mut Making) -> Made {
    let mut fields =
        options.texts("fields")?.ok_or_else(|| wrong("fields", "required property is missing"))?;
    if fields.is_empty() {
        return Err(wrong("fields", "must specify at least one field"));
    }
    // The order in which they are named makes no difference.
    fields.sort_unstable();
    let fields = fields.iter().map(|field| Path::new(field)).collect::<Result<_>>()?;
    let target = Path::new(options.text_if_any("target_field")?.as_deref().unwrap_or("fingerprint"))?;
    let salt = options.text_if_any("salt")?.unwrap_or_default();
    let name = options.text_if_any("method")?;
    let name = name.as_deref().unwrap_or("SHA-1");
    let method = METHODS.iter().find(|(known, _)| *known == name).map(|(_, method)| *method);
    let method = method.ok_or_else(|| {
        let known = METHODS.map(|(name, _)| name).join(",");
        wrong("method", format!("[{name}] must be one of the supported hash methods [{known}]"))
    })?;
    let ignore_missing = options.flag("ignore_missing", false)?;
    Ok(Box::new(Fingerprint { fields, target, salt, method, ignore_missing }))
}

/// Writes a value the way Elasticsearch does before it takes the hash, so
/// that both give a document the same fingerprint: a zero before each value,
/// numbers with their lowest byte first, objects in the order of their keys.
fn write(value: &Value, out: &mut Vec<u8>) -> Result<()> {
    match value {
        Value::List(items) => return items.iter().try_for_each(|item| write(item, out)),
        Value::Map(map) => {
            let mut members: Vec<_> = map.iter().collect();
            members.sort_unstable_by_key(|(key, _)| *key);
            return members.into_iter().try_for_each(|(key, value)| {
                out.push(0);
                out.extend(key.as_bytes());
                write(value, out)
            });
        }
        _ => out.push(0),
    }
    match value {
        Value::Bool(truth) => out.push((*truth).into()),
        Value::Int(number) => out.extend(number.to_le_bytes()),
        Value::Long(number) => out.extend(number.to_le_bytes()),
        Value::Float(number) => out.extend(number.to_le_bytes()),
        Value::Double(number) => out.extend(number.to_le_bytes()),
        Value::Str(text) => out.extend(text.as_bytes()),
        Value::Big(_) => {
            return Err(illegal(format!("cannot convert object of type [{}] to bytes", value.class())));
        }
        Value::Null | Value::List(_) | Value::Map(_) => {}
    }
    Ok(())
}

impl Processor for Fingerprint {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let mut bytes = self.salt.as_bytes().to_vec();
        let mut found = false;
        for field in &self.fields {
            match document.find(field) {
                Some(value) => {
                    found = true;
                    write(value, &mut bytes)?;
                }
                None if self.ignore_missing => {}
                None => {
                    let reason = format!("missing field [{}] when calculating fingerprint", field.text);
                    return Err(illegal(reason).into());
                }
            }
        }
        if found {
            document.set(&self.target, STANDARD.encode((self.method)(&bytes)))?;
        }
        Ok(Flow::Next)
    }
}

/// MurmurHash3 with 128 bits for machines of 64 bits, by Austin Appleby, who
/// placed it in the public domain.
fn murmur(bytes: &[u8]) -> [u8; 16] {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;
    let number = |bytes: &[u8]| {
        let mut whole = [0; 8];
        whole[..bytes.len()].copy_from_slice(bytes);
        u64::from_le_bytes(whole)
    };
    let first = |k: u64| k.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
    let second = |k: u64| k.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
    let finish = |mut h: u64| {
        h = (h ^ (h >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
        h = (h ^ (h >> 33)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        h ^ (h >> 33)
    };
    let (mut h1, mut h2) = (0u64, 0u64);
    let mut blocks = bytes.chunks_exact(16);
    for block in &mut blocks {
        h1 ^= first(number(&block[..8]));
        h1 = h1.rotate_left(27).wrapping_add(h2).wrapping_mul(5).wrapping_add(0x52dc_e729);
        h2 ^= second(number(&block[8..]));
        h2 = h2.rotate_left(31).wrapping_add(h1).wrapping_mul(5).wrapping_add(0x3849_5ab5);
    }
    let rest = blocks.remainder();
    h2 ^= second(number(&rest[rest.len().min(8)..]));
    h1 ^= first(number(&rest[..rest.len().min(8)]));
    h1 ^= bytes.len() as u64;
    h2 ^= bytes.len() as u64;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    (h1, h2) = (finish(h1), finish(h2));
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    let mut out = [0; 16];
    out[..8].copy_from_slice(&h1.to_be_bytes());
    out[8..].copy_from_slice(&h2.to_be_bytes());
    out
}

/// The options that name fields, and their defaults.
const PARTS: [(&str, &str); 8] = [
    ("source_ip", "source.ip"),
    ("source_port", "source.port"),
    ("destination_ip", "destination.ip"),
    ("destination_port", "destination.port"),
    ("iana_number", "network.iana_number"),
    ("icmp_type", "icmp.type"),
    ("icmp_code", "icmp.code"),
    ("transport", "network.transport"),
];

#[derive(Debug)]
struct CommunityId {
    /// In the order of `PARTS`.
    parts: Vec<Path>,
    target: Path,
    seed: u16,
    ignore_missing: bool,
}

pub fn community_id(options: &mut Options, _: &mut Making) -> Made {
    let mut read =
        |name: &str, default: &str| Path::new(options.text_if_any(name)?.as_deref().unwrap_or(default));
    let parts = PARTS.iter().map(|(name, default)| read(name, default)).collect::<Result<_>>()?;
    let target = read("target_field", "network.community_id")?;
    let seed = options.int("seed")?.unwrap_or(0);
    let seed = seed.try_into().map_err(|_| wrong("seed", "must be a value between 0 and 65535"))?;
    let ignore_missing = options.flag("ignore_missing", true)?;
    Ok(Box::new(CommunityId { parts, target, seed, ignore_missing }))
}

impl CommunityId {
    fn flow(&self, document: &Document) -> Result<Option<Traffic>> {
        let get = |at: usize| -> Result<Option<&Value>> {
            match document.get(&self.parts[at]) {
                Ok(value) => Ok(Some(value).filter(|value| !value.is_null())),
                Err(_) if self.ignore_missing => Ok(None),
                Err(why) => Err(why),
            }
        };
        let if_any = |at: usize| document.find(&self.parts[at]);
        let text = |at: usize| match get(at)? {
            None => Ok(None),
            Some(Value::Str(text)) => Ok(Some(text.as_str())),
            Some(other) => Err(crate::document::not_castable(&self.parts[at], other, "java.lang.String")),
        };
        let (Some(source), Some(target)) = (text(0)?, text(2)?) else { return Ok(None) };
        let named = match if_any(4) {
            Some(number) => Some(number),
            None => get(7)?,
        };
        let Some(named) = named else { return Ok(None) };
        let protocol = match named.show().parse::<i64>() {
            Ok(number) => u8::try_from(number)
                .ok()
                .filter(|number| *number > 0)
                .ok_or_else(|| illegal(format!("invalid transport protocol number [{number}]")))?,
            Err(_) => {
                let name = named.show();
                protocol(&name).ok_or_else(|| {
                    illegal(format!("could not convert string [{name}] to transport protocol"))
                })?
            }
        };
        let port = |at: usize, what: &str| {
            let value = if_any(at);
            let shown = value.map_or("null".to_string(), Value::show);
            let number = match value {
                None => 0,
                Some(_) => shown
                    .parse::<i64>()
                    .map_err(|_| illegal(format!("unable to parse {what} port [{shown}]")))?,
            };
            let port = u16::try_from(number).ok().filter(|port| *port > 0);
            port.ok_or_else(|| illegal(format!("invalid {what} port [{shown}]")))
        };
        let code = |at: usize| if_any(at).and_then(|value| value.show().parse::<u8>().ok()).unwrap_or(0);
        let ends = match protocol {
            6 | 17 | 132 => Some(Ends::Ports(port(1, "source")?, port(3, "destination")?)),
            1 | 58 => Some(Ends::Icmp { kind: code(5).into(), code: code(6).into() }),
            _ => None,
        };
        Ok(Some(Traffic { source: read_ip(source)?, target: read_ip(target)?, protocol, ends }))
    }
}

impl Processor for CommunityId {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        match self.flow(document)? {
            Some(flow) => document.set(&self.target, flow.id(self.seed))?,
            None if self.ignore_missing => {}
            None => return Err(illegal("unable to construct flow from document").into()),
        }
        Ok(Flow::Next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::read;

    #[test]
    fn fingerprints_are_those_of_elasticsearch() {
        let hash = |text: &str, method: &str| {
            let mut bytes = Vec::new();
            write(&read(text).unwrap(), &mut bytes).unwrap();
            let method = METHODS.iter().find(|(name, _)| *name == method).unwrap().1;
            STANDARD.encode(method(&bytes))
        };
        for (text, hashed) in [
            ("\"x\"", "uR3zZCvTaXoexrjMm/vEbvFAB2w="),
            ("[\"x\",5]", "m58QUJRUyPWmUX+uwCmrwnBIfv8="),
            ("3000000000", "6yu5Hq8yxiwNuIw9dMCJoyXiZwk="),
            ("true", "PylUZFNni4VZMcF0qX1sCJS49UY="),
            ("1.5", "nVM4WwnKOhH6jCrYGvNLv20qLdo="),
            ("[1,\"2\",[3]]", "+Ezmp1XUHsH7Sx858p4CbRu0NIw="),
            (r#"{"k":"v","a":[1,null]}"#, "qgG+ni+gV6zwddh6CxykI1Ph6+4="),
        ] {
            assert_eq!(hash(text, "SHA-1"), hashed, "{text}");
        }
        assert_eq!(hash("\"x\"", "MD5"), "QJq+kPYTbin89q9BaVDNag==");
        assert_eq!(hash("\"x\"", "SHA-256"), "PH6byTDck/AfppmF7yQtn56GHzxTVaokzl70tLinDMs=");
        assert_eq!(hash("\"x\"", "MurmurHash3"), "mbtCz0HWh7F+J1lV1jfouw==");
    }

    #[test]
    fn murmur_of_known_texts() {
        let show = |text: &str| murmur(text.as_bytes()).map(|byte| format!("{byte:02x}")).concat();
        assert_eq!(show(""), "00000000000000000000000000000000");
        assert_eq!(show("hello"), "cbd8a7b341bd9b025b1e906a48ae1d19");
        assert_eq!(show("The quick brown fox jumps over the lazy dog"), "e34bbc7bbc071b6c7a433ca9c49a9347");
    }
}
