//! `network_direction` and `registered_domain`: what addresses and names of
//! hosts tell about a connection.

use std::borrow::Cow;
use std::net::IpAddr;

use psl::{Psl, Type};
use ruskdb_script::Escape;

use super::convert::read_ip;
use super::{Made, Processor};
use crate::config::{Options, wrong};
use crate::document::{Document, not_castable};
use crate::error::{Result, class_cast, illegal, not_a_number};
use crate::path::Path;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::template::Text;
use crate::value::Value;

#[derive(Debug)]
enum Networks {
    Given(Vec<Text>),
    Field(Path),
}

#[derive(Debug)]
struct Direction {
    source: Path,
    target: Path,
    result: Path,
    networks: Networks,
    ignore_missing: bool,
}

pub fn network_direction(options: &mut Options, _: &mut Making) -> Made {
    let mut read =
        |name: &str, default: &str| Path::new(options.text_if_any(name)?.as_deref().unwrap_or(default));
    let source = read("source_ip", "source.ip")?;
    let target = read("destination_ip", "destination.ip")?;
    let result = read("target_field", "network.direction")?;
    let ignore_missing = options.flag("ignore_missing", true)?;
    let given = options.texts("internal_networks")?;
    let networks = match (given, options.text_if_any("internal_networks_field")?) {
        (Some(_), Some(_)) => {
            let why = "and [internal_networks_field] cannot both be used in the same processor";
            return Err(wrong("internal_networks", why));
        }
        (None, None) => {
            return Err(wrong("internal_networks", "or [internal_networks_field] must be specified"));
        }
        (Some(given), None) => {
            Networks::Given(given.iter().map(|text| Text::new(text, Escape::Json)).collect::<Result<_>>()?)
        }
        (None, Some(field)) => Networks::Field(Path::new(&field)?),
    };
    Ok(Box::new(Direction { source, target, result, networks, ignore_missing }))
}

impl Direction {
    fn networks<'a>(&self, document: &'a Document) -> Result<Option<Cow<'a, [Value]>>> {
        let field = match &self.networks {
            Networks::Given(texts) => {
                let texts = texts.iter().map(|text| text.render(document).map(Value::Str));
                return texts.collect::<Result<Vec<_>>>().map(|texts| Some(texts.into()));
            }
            Networks::Field(field) => field,
        };
        match document.get(field) {
            Ok(Value::List(items)) => Ok(Some(items.as_slice().into())),
            Ok(Value::Null) => Ok(None),
            Ok(other) => Err(not_castable(field, other, "java.util.ArrayList")),
            Err(_) if self.ignore_missing => Ok(None),
            Err(why) => Err(why),
        }
    }

    /// Looks at no more than it takes: a document without one of the
    /// addresses may have anything in place of the others.
    fn between(&self, document: &Document) -> Result<Option<&'static str>> {
        let Some(networks) = self.networks(document)? else { return Ok(None) };
        let ip = |path: &Path| match document.get(path) {
            Ok(Value::Str(text)) => Ok(Some(text)),
            Ok(Value::Null) => Ok(None),
            Ok(other) => Err(not_castable(path, other, "java.lang.String")),
            Err(_) if self.ignore_missing => Ok(None),
            Err(why) => Err(why),
        };
        let Some(source) = ip(&self.source)? else { return Ok(None) };
        let Some(target) = ip(&self.target)? else { return Ok(None) };
        Ok(Some(match (is_internal(source, &networks)?, is_internal(target, &networks)?) {
            (true, true) => "internal",
            (true, false) => "outbound",
            (false, true) => "inbound",
            (false, false) => "external",
        }))
    }
}

impl Processor for Direction {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        match self.between(document)? {
            Some(direction) => document.set(&self.result, direction)?,
            None if self.ignore_missing => {}
            None => return Err(illegal("unable to calculate network direction from document").into()),
        }
        Ok(Flow::Next)
    }
}

fn is_internal(address: &str, networks: &[Value]) -> Result<bool> {
    let mut read = None;
    for network in networks {
        let Value::Str(network) = network else {
            return Err(class_cast(network.class(), "java.lang.String"));
        };
        let address = match read {
            Some(address) => address,
            None => *read.insert(read_ip(address)?.to_canonical()),
        };
        if is_in(address, network)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether an address is in a network, which has a name or is written as
/// `10.0.0.0/8`.
fn is_in(address: IpAddr, network: &str) -> Result<bool> {
    let is_broadcast = matches!(address, IpAddr::V4(ip) if ip.is_broadcast());
    let is_link_local = match address {
        IpAddr::V4(ip) => ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unicast_link_local(),
    };
    // How far a multicast address of version 6 reaches.
    let reach = match address {
        IpAddr::V6(ip) if ip.is_multicast() => ip.segments()[0] & 0xf,
        _ => 0,
    };
    let is_link_multicast = match address {
        IpAddr::V4(ip) => ip.octets()[..3] == [224, 0, 0],
        IpAddr::V6(_) => reach == 2,
    };
    let is_private = match address {
        IpAddr::V4(ip) => ip.is_private(),
        IpAddr::V6(ip) => ip.octets()[0] == 0xfd,
    };
    let is_special = is_broadcast || address.is_unspecified() || address.is_loopback() || is_link_local;
    Ok(match network {
        "loopback" => address.is_loopback(),
        "unicast" | "global_unicast" => !is_special && !address.is_multicast(),
        "multicast" => address.is_multicast(),
        "interface_local_multicast" => reach == 1,
        "link_local_unicast" => is_link_local,
        "link_local_multicast" => is_link_multicast,
        "private" => is_private,
        "public" => !is_special && !is_private && !is_link_multicast && reach != 1,
        "unspecified" => address.is_unspecified(),
        _ => return is_in_range(address, network),
    })
}

/// An address as a number of version 6, in which those of version 4 have
/// their place.
fn as_number(address: IpAddr) -> u128 {
    match address {
        IpAddr::V4(ip) => ip.to_ipv6_mapped().to_bits(),
        IpAddr::V6(ip) => ip.to_bits(),
    }
}

fn is_in_range(address: IpAddr, network: &str) -> Result<bool> {
    let Some((start, length)) = network.split_once('/') else {
        return Ok(read_ip(network)?.to_canonical() == address);
    };
    if length.is_empty() || length.contains('/') {
        return Err(illegal(format!("Expected [ip/prefix] but was [{network}]")));
    }
    let start_ip = read_ip(start)?;
    let bits: i32 = length.parse().map_err(|_| not_a_number(length))?;
    let (bits, skipped) = match start_ip {
        IpAddr::V4(_) if (0..=32).contains(&bits) => (bits, 96),
        IpAddr::V6(ip) if ip.to_ipv4_mapped().is_some() => {
            let reason = format!(
                "CIDR notation is not allowed with IPv6-mapped IPv4 address [{start}]: the prefix could be one \
                 of either version"
            );
            return Err(illegal(reason));
        }
        IpAddr::V6(_) if (0..=128).contains(&bits) => (bits, 0),
        _ => {
            return Err(illegal(format!(
                "Illegal prefix length [{bits}] in [{network}]. Must be 0-32 for IPv4 ranges, 0-128 for IPv6 \
                 ranges"
            )));
        }
    };
    let differing = as_number(address) ^ as_number(start_ip);
    Ok(differing.leading_zeros() >= bits.unsigned_abs() + skipped)
}

#[derive(Debug)]
struct RegisteredDomain {
    field: Path,
    /// What the names of the fields to write begin with.
    prefix: String,
    ignore_missing: bool,
}

pub fn registered_domain(options: &mut Options, _: &mut Making) -> Made {
    let field = Path::new(&options.text("field")?)?;
    let prefix = match options.text_if_any("target_field")?.unwrap_or_default() {
        target if target.is_empty() => target,
        target => target + ".",
    };
    let ignore_missing = options.flag("ignore_missing", true)?;
    Ok(Box::new(RegisteredDomain { field, prefix, ignore_missing }))
}

/// The part of a name in lower case that someone has registered, which is
/// empty if all of it is a public suffix, and that suffix.
fn registered(domain: &str) -> Option<(&str, &str)> {
    if let Some(suffix) = domain.strip_prefix('.') {
        return registered(suffix).filter(|(name, _)| name.is_empty()).map(|_| ("", domain));
    }
    let labels = domain.rsplit('.').map(str::as_bytes);
    // None says that the list does not know the name.
    let found = psl::List.find(labels);
    let kind = found.typ?;
    let length = found.len;
    let suffix = domain.get(domain.len().checked_sub(length)?..)?;
    let name = match kind {
        // Those who let others have names below theirs registered it too.
        Type::Private => suffix,
        Type::Icann => match domain[..domain.len() - length].strip_suffix('.') {
            None => return Some(("", suffix)),
            Some(before) => &domain[before.rfind('.').map_or(0, |at| at + 1)..],
        },
    };
    Some((name, name.split_once('.').map_or("", |(_, suffix)| suffix)))
}

impl Processor for RegisteredDomain {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        let domain = match document.get(&self.field) {
            Ok(Value::Str(domain)) => domain.clone(),
            Ok(Value::Null) => String::new(),
            Ok(other) => return Err(not_castable(&self.field, other, "java.lang.String").into()),
            Err(_) if self.ignore_missing => return Ok(Flow::Next),
            Err(why) => return Err(why.into()),
        };
        let lower = domain.to_ascii_lowercase();
        let Some((name, suffix)) = registered(&lower) else {
            return match self.ignore_missing {
                true => Ok(Flow::Next),
                false => Err(illegal("unable to set domain information for document").into()),
            };
        };
        let mut set =
            |key: &str, value: &str| document.set(&Path::new(&format!("{}{key}", self.prefix))?, value);
        set("domain", &domain)?;
        if !name.is_empty() {
            set("registered_domain", name)?;
        }
        set("top_level_domain", suffix)?;
        let before = domain.strip_suffix(name).filter(|_| !name.is_empty());
        if let Some(subdomain) = before.and_then(|before| before.strip_suffix('.')) {
            set("subdomain", subdomain)?;
        }
        Ok(Flow::Next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains_end_in_public_suffixes() {
        for (domain, name, suffix) in [
            ("www.example.co.uk", "example.co.uk", "co.uk"),
            ("example.com", "example.com", "com"),
            ("a.b.kobe.jp", "a.b.kobe.jp", "b.kobe.jp"),
            ("a.city.kobe.jp", "city.kobe.jp", "kobe.jp"),
            ("a.xn--55qx5d.cn", "a.xn--55qx5d.cn", "xn--55qx5d.cn"),
            ("食狮.公司.cn", "食狮.公司.cn", "公司.cn"),
            ("me.github.io", "github.io", "io"),
            ("a..com", ".com", "com"),
            ("co.uk", "", "co.uk"),
            ("foo.ck", "", "foo.ck"),
            (".com", "", ".com"),
        ] {
            assert_eq!(registered(domain), Some((name, suffix)), "{domain}");
        }
        for unknown in ["", ".", "localhost", "a.b.unknown", "example.com.", ".example.com", "1.2.3.4", "::1"]
        {
            assert_eq!(registered(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn addresses_are_in_networks() {
        let addresses = [
            "127.0.0.1",
            "::1",
            "10.1.2.3",
            "172.32.0.1",
            "8.8.8.8",
            "224.0.0.1",
            "224.0.1.1",
            "169.254.1.1",
            "fe80::1",
            "fc00::1",
            "fd12::1",
            "ff01::1",
            "ff02::1",
            "ff05::1",
            "0.0.0.0",
            "::",
            "255.255.255.255",
            "::ffff:10.0.0.1",
        ];
        // As Elasticsearch has them.
        for (network, inside) in [
            ("loopback", "127.0.0.1 ::1"),
            ("unicast", "10.1.2.3 172.32.0.1 8.8.8.8 fc00::1 fd12::1 ::ffff:10.0.0.1"),
            ("multicast", "224.0.0.1 224.0.1.1 ff01::1 ff02::1 ff05::1"),
            ("interface_local_multicast", "ff01::1"),
            ("link_local_unicast", "169.254.1.1 fe80::1"),
            ("link_local_multicast", "224.0.0.1 ff02::1"),
            ("private", "10.1.2.3 fd12::1 ::ffff:10.0.0.1"),
            ("public", "172.32.0.1 8.8.8.8 224.0.1.1 fc00::1 ff05::1"),
            ("unspecified", "0.0.0.0 ::"),
            ("10.9.9.9/8", "10.1.2.3 ::ffff:10.0.0.1"),
            ("fe80::/10", "fe80::1"),
            ("8.8.8.8", "8.8.8.8"),
        ] {
            let found = addresses.iter().filter(|ip| is_internal(ip, &[network.into()]).unwrap());
            assert_eq!(found.copied().collect::<Vec<_>>().join(" "), inside, "{network}");
        }
        for broken in
            ["nope", "", "10.0.0.0/33", "10.0.0.0/", "10.0.0.0/8/9", "::1/129", "::ffff:10.0.0.0/104"]
        {
            assert!(is_internal("10.0.0.1", &[broken.into()]).is_err(), "{broken}");
        }
    }
}
