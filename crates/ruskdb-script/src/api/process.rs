//! `Processors`: what some ingest processors do, as functions.

use std::net::IpAddr;

use ruskdb_common::Problem;
use ruskdb_extract::{Ends, Flow, Uri, decode_form, parse_bytes};

use super::Builder;
use crate::error::{Result, Thrown, illegal_argument, null_pointer, throw};
use crate::json;
use crate::map::{Map, MapKind};
use crate::ops::wrong_class;
use crate::types::{self, ty};
use crate::value::Value;
use crate::vm::Vm;

pub(super) fn install(b: &mut Builder) {
    b.class(types::PROCESSORS)
        .fixed("long bytes(String)", |_, a| match a[0].as_str() {
            Ok(text) => parse_bytes(text).map(Value::Long).map_err(refused),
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
        .fixed("String urlDecode(String)", |_, a| {
            decode_form(a[0].as_str()?).map(Value::str).map_err(refused)
        })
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

/// The exception a refusal stands for.
fn refused(problem: Problem) -> Thrown {
    let class = match problem.kind {
        "parse_exception" => types::ES_PARSE,
        "number_format_exception" => types::NUMBER_FORMAT,
        _ => types::ILLEGAL_ARGUMENT,
    };
    let thrown = throw(class, problem.reason);
    match problem.cause {
        Some(cause) => thrown.because(&refused(*cause)),
        None => thrown,
    }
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
    let Some(uri) = Uri::parse(text) else {
        return Err(illegal_argument(format!("unable to parse URI [{text}]")));
    };
    let parts = Map::new(MapKind::Hash);
    let user = uri.user();
    for (name, value) in [
        ("fragment", uri.fragment.as_deref()),
        ("scheme", uri.scheme.as_deref()),
        ("query", uri.query.as_deref()),
        ("user_info", uri.user_info.as_deref()),
        ("username", user.map(|user| user.0)),
        ("password", user.map(|user| user.1)),
        ("domain", uri.domain.as_deref()),
        ("path", uri.path.as_deref()),
        ("extension", uri.extension()),
    ] {
        if let Some(value) = value {
            parts.put_str(name, Value::str(value));
        }
    }
    if let Some(port) = uri.port {
        parts.put_str("port", Value::Int(port));
    }
    Ok(Value::Map(parts))
}

// Community IDs.

fn protocol(number: &Value, name: &Value) -> Result<u8> {
    if let Some(number) = as_number(number) {
        return u8::try_from(number).map_err(|_| illegal_argument(format!("invalid iana number [{number}]")));
    }
    let name = match name {
        Value::Str(name) => name.as_str().to_lowercase(),
        Value::Null => return Err(no_flow()),
        other => return Err(wrong_class(other, ty::STRING)),
    };
    match ruskdb_extract::protocol(&name) {
        Some(number) => Ok(number),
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

fn community_id(a: &[Value], seed: i32) -> Result {
    let address = |value: &Value| -> Result<IpAddr> {
        let Ok(text) = value.as_str() else { return Err(no_flow()) };
        text.parse().map_err(|_| illegal_argument(format!("'{text}' is not an IP string literal.")))
    };
    let (source, target) = (address(&a[0])?, address(&a[1])?);
    let protocol = protocol(&a[2], &a[3])?;
    let ends = match protocol {
        6 | 17 | 132 => Some(Ends::Ports(port(&a[4], "source")?, port(&a[5], "destination")?)),
        1 | 58 => {
            let kind = as_number(&a[6]).unwrap_or(0) as u16;
            Some(Ends::Icmp { kind, code: as_number(&a[7]).unwrap_or(0) as u16 })
        }
        _ => None,
    };
    Ok(Value::str(Flow { source, target, protocol, ends }.id(seed as u16)))
}
