//! `Processors`: what some ingest processors do, as functions.

use std::net::IpAddr;

use base64::Engine;
use sha1::{Digest, Sha1};

use super::Builder;
use crate::error::{Result, illegal_argument, null_pointer, throw};
use crate::json;
use crate::map::{Map, MapKind};
use crate::ops::wrong_class;
use crate::types::{self, ty};
use crate::value::Value;
use crate::vm::Vm;

pub(super) fn install(b: &mut Builder) {
    b.class(types::PROCESSORS)
        .fixed("long bytes(String)", |_, a| match a[0].as_str() {
            Ok(text) => bytes(text).map(Value::Long),
            Err(_) => Err(null_pointer(
                "Cannot invoke \"org.elasticsearch.common.unit.ByteSizeValue.getBytes()\" because the value is null",
            )),
        })
        .fixed("String lowercase(String)", |_, a| match a[0].as_str() {
            Ok(text) => Ok(Value::str(text.to_lowercase())),
            Err(_) => Err(no_value("String.toLowerCase(java.util.Locale)")),
        })
        .fixed("String uppercase(String)", |_, a| match a[0].as_str() {
            Ok(text) => Ok(Value::str(text.to_uppercase())),
            Err(_) => Err(no_value("String.toUpperCase(java.util.Locale)")),
        })
        .fixed("String urlDecode(String)", |_, a| url_decode(a[0].as_str()?, true).map(Value::str))
        .fixed("Object json(Object)", |_, a| read_json(&a[0], true))
        .fixed("Object jsonLenient(Object)", |_, a| read_json(&a[0], false))
        .fixed("void json(Map, String)", |vm, a| add_json(vm, a, true))
        .fixed("void jsonLenient(Map, String)", |vm, a| add_json(vm, a, false))
        .fixed("Map uriParts(String)", |_, a| uri_parts(a[0].as_str()?))
        .fixed("String communityId(String, String, Object, Object, Object, Object, Object, Object)", |_, a| {
            community_id(a, 0)
        })
        .fixed("String communityId(String, String, Object, Object, Object, Object, Object, Object, int)", |_, a| {
            community_id(a, a[8].to_i32())
        });
}

fn no_value(method: &str) -> crate::error::Thrown {
    null_pointer(format!("Cannot invoke \"{method}\" because \"value\" is null"))
}

/// `1.5kb` as a number of bytes.
fn bytes(text: &str) -> Result<i64> {
    let name = || format!("failed to parse setting [Ingest Field] with value [{text}] as a size in bytes");
    let lower = text.trim().to_lowercase();
    if lower == "0" || lower == "-1" {
        return Ok(if lower == "0" { 0 } else { -1 });
    }
    let units = [
        ("pb", 5),
        ("p", 5),
        ("tb", 4),
        ("t", 4),
        ("gb", 3),
        ("g", 3),
        ("mb", 2),
        ("m", 2),
        ("kb", 1),
        ("k", 1),
        ("b", 0),
    ];
    let found = units.iter().find_map(|(unit, power)| Some((lower.strip_suffix(unit)?.trim(), *power)));
    let Some((number, power)) = found else {
        return Err(throw(types::ES_PARSE, format!("{}: unit is missing or unrecognized", name())));
    };
    let factor = 1i64 << (10 * power);
    if let Ok(whole) = number.parse::<i64>() {
        return whole.checked_mul(factor).ok_or_else(|| {
            let cause = illegal_argument(format!(
                "Values greater than {} bytes are not supported: {}{}",
                i64::MAX,
                number,
                lower.trim_start_matches(number).trim()
            ));
            throw(types::ES_PARSE, name()).because(&cause)
        });
    }
    match number.parse::<f64>() {
        Ok(number) => Ok((number * factor as f64) as i64),
        Err(_) => Err(throw(types::ES_PARSE, format!("failed to parse [{text}]"))),
    }
}

/// Undoes `%20` and, in forms, `+`.
fn url_decode(text: &str, plus: bool) -> Result<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        match byte {
            b'+' if plus => out.push(b' '),
            b'%' => {
                let (Some(high), Some(low)) = (rest.next(), rest.next()) else {
                    return Err(illegal_argument("URLDecoder: Incomplete trailing escape (%) pattern"));
                };
                let digit = |byte: u8| {
                    let c = byte as char;
                    c.to_digit(16).ok_or_else(|| {
                        illegal_argument(format!(
                            "URLDecoder: Illegal hex characters in escape (%) pattern - \
                             not a hexadecimal digit: \"{c}\" = {byte}"
                        ))
                    })
                };
                out.push((digit(high)? * 16 + digit(low)?) as u8);
            }
            other => out.push(other),
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn read_json(value: &Value, strict: bool) -> Result {
    let text = value.to_text()?;
    match text.trim().is_empty() {
        true => Ok(Value::Null),
        false => json::load(&text, strict),
    }
}

/// Puts the fields of an object that is written in a field into the map.
fn add_json(vm: &mut Vm, a: &[Value], strict: bool) -> Result {
    let text = super::map::get(vm, &a[0], &a[1])?;
    let read = if text.is_null() { Value::Null } else { read_json(&text, strict)? };
    if !matches!(read, Value::Map(_)) {
        return Err(illegal_argument("cannot add non-map fields to root of document"));
    }
    for (key, value) in super::map::entries(vm, &read)? {
        super::map::put(vm, &a[0], key, value)?;
    }
    Ok(Value::Null)
}

fn uri_parts(text: &str) -> Result {
    let allowed = |c: char| !c.is_whitespace() && !"<>\"{}|\\^`".contains(c);
    if !text.chars().all(allowed) {
        return Err(illegal_argument(format!("unable to parse URI [{text}]")));
    }
    let parts = Map::new(MapKind::Hash);
    let put = |name: &str, value: &str| {
        // Everything but the scheme and host is shown without its escapes.
        let value = url_decode(value, false).unwrap_or_else(|_| value.to_string());
        parts.put_str(name, Value::str(value));
    };
    let (rest, fragment) = text.split_once('#').map_or((text, None), |(a, b)| (a, Some(b)));
    if let Some(fragment) = fragment {
        put("fragment", fragment);
    }
    let is_scheme = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    };
    let (scheme, rest) = match rest.split_once(':') {
        Some((scheme, rest)) if is_scheme(scheme) => (Some(scheme), rest),
        _ => (None, rest),
    };
    if let Some(scheme) = scheme {
        put("scheme", scheme);
        if !rest.starts_with('/') {
            // `mailto:` and its like have no parts.
            return Ok(Value::Map(parts));
        }
    }
    let (rest, query) = rest.split_once('?').map_or((rest, None), |(a, b)| (a, Some(b)));
    if let Some(query) = query {
        put("query", query);
    }
    let mut path = rest;
    let mut port = None;
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find('/').unwrap_or(after.len());
        let authority = &after[..end];
        path = &after[end..];
        let (user, host) = authority.rsplit_once('@').map_or((None, authority), |(a, b)| (Some(a), b));
        if let Some(user) = user {
            put("user_info", user);
            if let Some((name, password)) = user.split_once(':') {
                put("username", name);
                put("password", password);
            }
        }
        let (host, number) = match host.rsplit_once(':') {
            Some((host, number)) if !number.contains(']') => (host, number.parse::<i32>().ok()),
            _ => (host, None),
        };
        port = number;
        if !host.is_empty() {
            put("domain", host);
        }
    }
    put("path", path);
    let last = path.rsplit('/').next().unwrap_or_default();
    if let Some((_, extension)) = last.rsplit_once('.') {
        put("extension", extension);
    }
    if let Some(port) = port {
        parts.put_str("port", Value::Int(port));
    }
    Ok(Value::Map(parts))
}

// Community IDs, by the public specification.

/// Numbers of protocols by name.
const PROTOCOLS: [(&str, u8); 11] = [
    ("icmp", 1),
    ("igmp", 2),
    ("tcp", 6),
    ("udp", 17),
    ("gre", 47),
    ("icmp6", 58),
    ("icmpv6", 58),
    ("ipv6-icmp", 58),
    ("eigrp", 88),
    ("ospf", 89),
    ("pim", 103),
];

fn protocol(number: &Value, name: &Value) -> Result<u8> {
    if let Some(number) = as_number(number) {
        return u8::try_from(number).map_err(|_| illegal_argument(format!("invalid iana number [{number}]")));
    }
    let name = match name {
        Value::Str(name) => name.as_str().to_lowercase(),
        Value::Null => return Err(no_flow()),
        other => return Err(wrong_class(other, ty::STRING)),
    };
    match PROTOCOLS.iter().find(|(known, _)| *known == name) {
        Some((_, number)) => Ok(*number),
        None => Err(illegal_argument(format!("could not convert string [{name}] to transport protocol"))),
    }
}

fn no_flow() -> crate::error::Thrown {
    illegal_argument("unable to construct flow from document")
}

fn as_number(value: &Value) -> Option<i64> {
    match value {
        Value::Str(text) => text.as_str().parse().ok(),
        value if value.is_number() => Some(value.to_i64()),
        _ => None,
    }
}

fn port(value: &Value, name: &str) -> Result<u16> {
    as_number(value).filter(|port| *port > 0).and_then(|port| u16::try_from(port).ok()).ok_or_else(|| {
        illegal_argument(format!("invalid {name} port [{}]", value.to_text().unwrap_or_default()))
    })
}

/// The other half of a question and answer in ICMP. Both get the same ID.
fn answer(v6: bool, kind: u16) -> Option<u16> {
    let pairs: &[(u16, u16)] = if v6 {
        &[(128, 129), (133, 134), (135, 136), (130, 131), (139, 140), (144, 145)]
    } else {
        &[(8, 0), (13, 14), (15, 16), (10, 9), (17, 18)]
    };
    pairs.iter().find_map(|(ask, reply)| match kind {
        k if k == *ask => Some(*reply),
        k if k == *reply => Some(*ask),
        _ => None,
    })
}

fn community_id(a: &[Value], seed: i32) -> Result {
    let address = |value: &Value| -> Result<IpAddr> {
        let Ok(text) = value.as_str() else { return Err(no_flow()) };
        text.parse().map_err(|_| illegal_argument(format!("'{text}' is not an IP string literal.")))
    };
    let (source, target) = (address(&a[0])?, address(&a[1])?);
    let protocol = protocol(&a[2], &a[3])?;
    let mut one_way = false;
    let ports = match protocol {
        6 | 17 | 132 => Some((port(&a[4], "source")?, port(&a[5], "destination")?)),
        1 | 58 => {
            let kind = as_number(&a[6]).unwrap_or(0) as u16;
            let code = as_number(&a[7]).unwrap_or(0) as u16;
            let reply = answer(protocol == 58, kind);
            one_way = reply.is_none();
            Some((kind, reply.unwrap_or(code)))
        }
        _ => None,
    };
    let octets = |ip: IpAddr| match ip {
        IpAddr::V4(ip) => ip.octets().to_vec(),
        IpAddr::V6(ip) => ip.octets().to_vec(),
    };
    let mut ends = [(octets(source), ports.map(|p| p.0)), (octets(target), ports.map(|p| p.1))];
    if !one_way && ends[1] < ends[0] {
        ends.swap(0, 1);
    }
    let mut hash = Sha1::new();
    hash.update((seed as u16).to_be_bytes());
    hash.update(&ends[0].0);
    hash.update(&ends[1].0);
    hash.update([protocol, 0]);
    for (_, port) in &ends {
        if let Some(port) = port {
            hash.update(port.to_be_bytes());
        }
    }
    Ok(Value::str(format!("1:{}", base64::engine::general_purpose::STANDARD.encode(hash.finalize()))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(bytes("1.5kb").unwrap(), 1536);
        assert_eq!(bytes("3g").unwrap(), 3 << 30);
        assert!(bytes("12").is_err());
    }

    #[test]
    fn known_community_ids() {
        // Example values of the specification.
        let id = |from: &str, to: &str, name: &str, ports: (i32, i32)| {
            let (a, b) = (Value::Int(ports.0), Value::Int(ports.1));
            let args =
                [Value::str(from), Value::str(to), Value::Null, Value::str(name), a.clone(), b.clone(), a, b];
            community_id(&args, 0).unwrap().to_text().unwrap()
        };
        assert_eq!(
            id("128.232.110.120", "66.35.250.204", "tcp", (34855, 80)),
            "1:LQU9qZlK+B5F3KDmev6m5PMibrg="
        );
        assert_eq!(
            id("66.35.250.204", "128.232.110.120", "tcp", (80, 34855)),
            "1:LQU9qZlK+B5F3KDmev6m5PMibrg="
        );
        assert_eq!(id("192.168.0.89", "192.168.0.1", "icmp", (8, 0)), "1:X0snYXpgwiv9TZtqg64sgzUn6Dk=");
    }
}
